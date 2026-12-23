use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

#[test]
fn select_one_and_ddl_dml_metadata() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let out = s.simple_query("SELECT 1 AS answer").expect("select");
    match &out[0].result {
        StatementResult::Rows { columns, rows, tag } => {
            assert_eq!(columns[0].name, "answer");
            assert_eq!(columns[0].type_oid, 23);
            assert_eq!(rows, &vec![vec![Datum::Int4(1)]]);
            assert_eq!(tag, "SELECT 1");
        }
        other => panic!("expected rows: {other:?}"),
    }
    let out = s.simple_query("CREATE TABLE t(id int primary key); INSERT INTO t VALUES (2),(1); SELECT id FROM t ORDER BY id").expect("DDL/DML");
    assert_eq!(out.iter().map(|x| x.result.tag()).collect::<Vec<_>>(), ["CREATE TABLE", "INSERT 0 2", "SELECT 2"]);
    match &out[2].result {
        StatementResult::Rows { rows, .. } => assert_eq!(rows, &vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]]),
        other => panic!("expected rows: {other:?}"),
    }
    assert_eq!(s.simple_query("INSERT INTO t VALUES (1)").unwrap_err().sqlstate.code(), "23505");
}

#[test]
fn deleting_rows_removes_unique_and_secondary_index_entries() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE delete_idx(id int primary key, k int unique, payload text); CREATE INDEX delete_payload ON delete_idx(payload); INSERT INTO delete_idx VALUES (1,10,'gone'),(2,20,'stay')",
    )
    .expect("setup");

    assert_eq!(s.simple_query("DELETE FROM delete_idx WHERE id = 1").expect("delete")[0].result.tag(), "DELETE 1");
    assert_eq!(s.simple_query("INSERT INTO delete_idx VALUES (3,10,'new')").expect("reuse unique key")[0].result.tag(), "INSERT 0 1");
    match &s.simple_query("SELECT id FROM delete_idx WHERE payload = 'gone'").expect("secondary index read")[0].result {
        StatementResult::Rows { rows, .. } => assert!(rows.is_empty()),
        other => panic!("expected rows: {other:?}"),
    }
    match &s.simple_query("SELECT id FROM delete_idx WHERE payload = 'new'").expect("new secondary entry")[0].result {
        StatementResult::Rows { rows, .. } => assert_eq!(rows, &vec![vec![Datum::Int4(3)]]),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn whole_string_parse_and_implicit_rollback() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    assert_eq!(s.simple_query("CREATE TABLE must_not_exist(id int); SELEC 1").unwrap_err().sqlstate.code(), "42601");
    assert_eq!(s.simple_query("SELECT * FROM must_not_exist").unwrap_err().sqlstate.code(), "42P01");
    s.simple_query("CREATE TABLE t(id int)").expect("create table");
    assert_eq!(s.simple_query("INSERT INTO t VALUES (1); SELECT 1/0").unwrap_err().sqlstate.code(), "22012");
    let out = s.simple_query("SELECT id FROM t").expect("read after failure");
    match &out[0].result {
        StatementResult::Rows { rows, .. } => assert!(rows.is_empty()),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn failed_explicit_transaction_and_savepoint() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE t(id int primary key)").expect("create");
    s.simple_query("BEGIN; INSERT INTO t VALUES (1)").expect("begin");
    assert_eq!(s.simple_query("SELECT 1/0").unwrap_err().sqlstate.code(), "22012");
    assert_eq!(s.txn_status(), pgarbor::TxnStatus::Failed);
    assert_eq!(s.simple_query("SELECT 1").unwrap_err().sqlstate.code(), "25P02");
    assert_eq!(s.simple_query("COMMIT").expect("failed commit")[0].result.tag(), "ROLLBACK");
    s.simple_query("BEGIN; SAVEPOINT a; CREATE TABLE rolled_back(id int); ROLLBACK TO a").expect("savepoint");
    assert_eq!(s.simple_query("SELECT * FROM rolled_back").unwrap_err().sqlstate.code(), "42P01");
    s.simple_query("ROLLBACK").expect("rollback");
    let out = s.simple_query("SELECT id FROM t").expect("rows");
    assert!(matches!(&out[0].result, StatementResult::Rows { rows, .. } if rows.is_empty()));
}

#[test]
fn unique_nulls_and_mixed_integer_join() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE t(id int unique); INSERT INTO t VALUES (NULL),(NULL),(1)").expect("NULL distinct");
    let out = s.simple_query("SELECT a.id FROM t a JOIN t b ON a.id::bigint = b.id WHERE a.id IS NOT NULL").expect("cross-type join");
    assert!(matches!(&out[0].result, StatementResult::Rows { rows, .. } if rows == &vec![vec![Datum::Int4(1)]]));
}

#[test]
fn show_and_txn_control_take_no_snapshot_and_rollback_discards() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("SELECT 1").expect("warm up");
    let out = s.simple_query("SHOW server_version").expect("SHOW needs no snapshot");
    assert_eq!(out[0].result.tag(), "SHOW");
    s.simple_query("CREATE TABLE t(a int primary key)").expect("create");
    s.simple_query("INSERT INTO t VALUES (1)").expect("insert");
    assert_eq!(s.simple_query("BEGIN").expect("begin")[0].result.tag(), "BEGIN");
    s.simple_query("INSERT INTO t VALUES (2)").expect("insert in block");
    assert_eq!(s.simple_query("ROLLBACK").expect("rollback")[0].result.tag(), "ROLLBACK");
    match &s.simple_query("SELECT count(*) FROM t").expect("count")[0].result {
        StatementResult::Rows { rows, .. } => assert_eq!(rows, &vec![vec![Datum::Int8(1)]]),
        other => panic!("expected rows: {other:?}"),
    }
    let out = s.simple_query("BEGIN; INSERT INTO t VALUES (3); ROLLBACK").expect("multi-statement block");
    assert_eq!(out.last().unwrap().result.tag(), "ROLLBACK");
}

fn count_rows(s: &mut pgarbor::Session, sql: &str) -> usize {
    match &s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))[0].result {
        StatementResult::Rows { rows, .. } => rows.len(),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn update_delete_information_schema_and_subquery_filter() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE t(a int primary key, b text); INSERT INTO t VALUES (1,'x'),(2,'y')").expect("setup");
    assert_eq!(s.simple_query("UPDATE t SET b = b || '!' WHERE a = 1").expect("update")[0].result.tag(), "UPDATE 1");
    assert_eq!(count_rows(&mut s, "SELECT 1 FROM t WHERE b = 'x!'"), 1);
    assert_eq!(s.simple_query("DELETE FROM t WHERE a = 2").expect("delete")[0].result.tag(), "DELETE 1");
    assert_eq!(count_rows(&mut s, "SELECT 1 FROM t"), 1);
    // information_schema columns are builtin domains (sql_identifier) and the WHERE must filter.
    assert_eq!(count_rows(&mut s, "SELECT table_name FROM information_schema.tables WHERE table_schema='public'"), 1);
    // A WHERE over a FROM-subquery (what views expand to) must not be dropped.
    assert_eq!(count_rows(&mut s, "SELECT * FROM (SELECT a+1 AS b FROM t) q WHERE b = 99"), 0);
    assert_eq!(count_rows(&mut s, "SELECT * FROM (SELECT a+1 AS b FROM t) q WHERE b = 2"), 1);
}

#[test]
fn identity_sequence_name_option() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    // SEQUENCE NAME may appear among the other options in any order (PG gram.y SeqOptList).
    s.simple_query(
        r#"CREATE TABLE t (id bigint PRIMARY KEY GENERATED ALWAYS AS IDENTITY (sequence name "t_id_seq" INCREMENT BY 1 START WITH 1 MINVALUE 1 MAXVALUE 9223372036854775807 CACHE 1), v int)"#,
    )
    .expect("identity with SEQUENCE NAME");
    s.simple_query("CREATE TABLE u (id int GENERATED BY DEFAULT AS IDENTITY (SEQUENCE NAME my_ids START WITH 40 INCREMENT 2))")
        .expect("explicit sequence name in a second table");
    s.simple_query("INSERT INTO u VALUES (DEFAULT)").expect("insert");
    // The identity sequence is the named one: its first value was 40, the next is 42.
    match &s.simple_query("SELECT nextval('my_ids')").expect("nextval")[0].result {
        StatementResult::Rows { rows, .. } => assert_eq!(rows, &vec![vec![Datum::Int8(42)]]),
        other => panic!("expected rows: {other:?}"),
    }
    // The name is taken: a second identity or sequence with it is 42P07.
    assert_eq!(
        s.simple_query("CREATE SEQUENCE my_ids").unwrap_err().sqlstate.code(),
        "42P07"
    );
    assert_eq!(
        s.simple_query("CREATE TABLE w (id int GENERATED ALWAYS AS IDENTITY (SEQUENCE NAME my_ids))")
            .unwrap_err()
            .sqlstate
            .code(),
        "42P07"
    );
    // ALTER ... ADD GENERATED takes the same option list.
    s.simple_query("CREATE TABLE t0 (a int NOT NULL, b int)").expect("create t0");
    s.simple_query("ALTER TABLE t0 ALTER COLUMN a ADD GENERATED ALWAYS AS IDENTITY (SEQUENCE NAME a_ids START 9)")
        .expect("add identity with SEQUENCE NAME");
    s.simple_query("INSERT INTO t0(b) VALUES (1)").expect("insert t0");
    assert_eq!(count_rows(&mut s, "SELECT 1 FROM t0 WHERE a = 9"), 1);
    match &s.simple_query("SELECT nextval('a_ids')").expect("nextval a_ids")[0].result {
        StatementResult::Rows { rows, .. } => assert_eq!(rows, &vec![vec![Datum::Int8(10)]]),
        other => panic!("expected rows: {other:?}"),
    }
    // Not a valid sequence option.
    assert_eq!(
        s.simple_query("CREATE TABLE x (id int GENERATED ALWAYS AS IDENTITY (SEQUENCE x))").unwrap_err().sqlstate.code(),
        "42601"
    );
}

#[test]
fn information_schema_columns_is_served_by_its_producer() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    // Virtual system views are served by their producers, not by re-parsing the stored definition
    // (whose `a.*` function arguments are whole-row references).
    assert!(count_rows(&mut s, "SELECT table_name FROM information_schema.columns") > 0);
    match &s
        .simple_query(
            "SELECT table_name, column_name, data_type, ordinal_position FROM information_schema.columns \
             WHERE table_schema = 'pg_catalog' AND table_name = 'pg_class' ORDER BY ordinal_position LIMIT 2",
        )
        .expect("pg_class columns")[0]
        .result
    {
        StatementResult::Rows { rows, .. } => assert_eq!(
            rows,
            &vec![
                vec![Datum::Text("pg_class".into()), Datum::Text("oid".into()), Datum::Text("oid".into()), Datum::Int4(1)],
                vec![Datum::Text("pg_class".into()), Datum::Text("relname".into()), Datum::Text("name".into()), Datum::Int4(2)],
            ]
        ),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn utility_and_transaction_control_can_be_first_on_fresh_session() {
    for sql in ["SHOW server_version", "BEGIN", "ROLLBACK", "SET application_name = 'first'", "SHOW ALL"] {
        let db = Database::in_memory().expect("database");
        let mut s = db.session("main", SessionOptions::default()).expect("fresh session");
        let out = s.simple_query_raw(sql);
        assert!(out.error.is_none(), "first statement {sql}: {:?}", out.error);
        assert_eq!(out.statements.len(), 1, "{sql}");
        if sql == "BEGIN" {
            assert_eq!(out.status, pgarbor::TxnStatus::InTransaction);
            assert_eq!(s.simple_query("ROLLBACK").expect("rollback")[0].result.tag(), "ROLLBACK");
        }
    }
}

#[test]
fn sql_function_pseudo_types_are_rejected_at_definition() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let e = s.simple_query("CREATE FUNCTION int_arg(internal) RETURNS int LANGUAGE sql AS 'SELECT 1'").unwrap_err();
    assert_eq!(e.sqlstate.code(), "42P13");
    assert_eq!(e.message, "SQL functions cannot have arguments of type internal");
    let e = s.simple_query("CREATE FUNCTION noargs() RETURNS anyelement LANGUAGE sql AS 'SELECT 1'").unwrap_err();
    assert_eq!(e.sqlstate.code(), "42P13");
    assert_eq!(e.message, "cannot determine result data type");
    let out = s.simple_query("SELECT count(*) FROM pg_proc WHERE proname IN ('int_arg', 'noargs')").expect("count");
    match &out[0].result {
        StatementResult::Rows { rows, .. } => assert_eq!(rows, &vec![vec![Datum::Int8(0)]]),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn stored_config_settings_and_text_search_config_are_validated() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE FUNCTION cfg1(text) RETURNS text LANGUAGE sql AS 'SELECT $1'").expect("create");
    s.simple_query("CREATE ROLE cfg_role").expect("role");
    assert_eq!(s.simple_query("ALTER FUNCTION cfg1(text) SET nosuchparam = 1").unwrap_err().sqlstate.code(), "42704");
    assert_eq!(s.simple_query("ALTER FUNCTION cfg1(text) SET work_mem = 'bogus'").unwrap_err().sqlstate.code(), "22023");
    assert_eq!(s.simple_query("ALTER ROLE cfg_role SET no_such_param = 1").unwrap_err().sqlstate.code(), "42704");
    assert_eq!(s.simple_query("ALTER ROLE cfg_role SET maintenance_work_mem = 'abc'").unwrap_err().sqlstate.code(), "22023");
    s.simple_query("ALTER ROLE cfg_role SET maintenance_work_mem = '64MB'").expect("valid role setting");
    s.simple_query("ALTER FUNCTION cfg1(text) SET search_path = admin, pg_temp").expect("valid function setting");
    assert_eq!(s.simple_query("SET default_text_search_config = 'nosuch'").unwrap_err().sqlstate.code(), "22023");
    s.simple_query("SET default_text_search_config = 'English'").expect("builtin config");
    s.simple_query("SET default_text_search_config = '\"pg_catalog\".\"english\"'").expect("quoted lowercase");
    assert_eq!(s.simple_query("SET default_text_search_config = '\"English\"'").expect_err("quoted mixed case").sqlstate.code(), "22023");
    let out = s.simple_query("SHOW default_text_search_config").expect("show");
    match &out[0].result {
        StatementResult::Rows { rows, .. } => assert_eq!(rows, &vec![vec![Datum::Text("pg_catalog.english".to_string())]]),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn current_setting_tracks_live_deferrable_not_the_session_default() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    for (start, end, expected) in [
        ("BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY DEFERRABLE", "COMMIT", "on"),
        ("BEGIN", "ROLLBACK", "off"),
        ("BEGIN ISOLATION LEVEL READ COMMITTED DEFERRABLE", "ROLLBACK", "on"),
        ("BEGIN NOT DEFERRABLE", "COMMIT", "off"),
    ] {
        s.simple_query(start).expect("begin");
        let show = s.simple_query("SHOW transaction_deferrable").expect("show");
        let query = s.simple_query("SELECT current_setting('transaction_deferrable'), current_setting('TRANSACTION_DEFERRABLE', true)").expect("read flag");
        let flag = Datum::Text(expected.into());
        assert!(matches!(&show[0].result, StatementResult::Rows { rows, .. } if rows == &vec![vec![flag.clone()]]));
        assert!(matches!(&query[0].result, StatementResult::Rows { rows, .. } if rows == &vec![vec![flag.clone(), flag.clone()]]), "{start}: {:?}", query[0].result);
        s.simple_query(end).expect("finish");
    }
}

#[test]
fn maintenance_transaction_guards_preserve_ordinary_operations() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE guard_t(id int); CREATE INDEX guard_i ON guard_t(id)").expect("setup");
    for sql in ["CLUSTER", "DROP /* comment */ INDEX CoNcUrReNtLy IF EXISTS guard_i"] {
        s.simple_query("BEGIN").expect("begin");
        let err = s.simple_query(sql).expect_err("prohibited inside transaction");
        assert_eq!(err.sqlstate.code(), "25001", "{sql}");
        assert_eq!(s.txn_status(), pgarbor::TxnStatus::Failed);
        s.simple_query("ROLLBACK").expect("rollback");
    }
    s.simple_query("BEGIN; CLUSTER guard_t USING guard_i; DROP INDEX guard_i; COMMIT").expect("ordinary maintenance");
}

#[test]
fn concurrent_drop_rejects_implicit_blocks_but_not_quoted_index_names() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(r#"CREATE TABLE t(x int); CREATE INDEX "concurrently" ON t(x); CREATE INDEX i ON t(x)"#).expect("setup");
    s.simple_query(r#"BEGIN; DROP INDEX "concurrently"; COMMIT"#).expect("ordinary quoted name");
    let err = s.simple_query("SELECT 1; DROP INDEX CONCURRENTLY i").expect_err("implicit block");
    assert_eq!(err.sqlstate.code(), "25001");
    s.simple_query("DROP INDEX CONCURRENTLY i").expect("standalone statement");
}

#[test]
fn serializable_rejects_write_skew_allowed_by_repeatable_read() {
    for (level, remaining) in [("REPEATABLE READ", 0), ("SERIALIZABLE", 1)] {
        let db = Database::in_memory().expect("create");
        let mut a = db.session("main", SessionOptions::default()).expect("session a");
        let mut b = db.session("main", SessionOptions::default()).expect("session b");
        a.simple_query("CREATE TABLE duty(id int PRIMARY KEY, active boolean); INSERT INTO duty VALUES (1,true),(2,true)")
            .expect("seed");
        let count = "SELECT count(*) FROM duty WHERE active";
        for session in [&mut a, &mut b] {
            session.simple_query(&format!("BEGIN ISOLATION LEVEL {level}")).expect("begin");
            match &session.simple_query(count).expect("read")[0].result {
                StatementResult::Rows { rows, .. } => assert_eq!(rows, &vec![vec![Datum::Int8(2)]]),
                other => panic!("expected initial count: {other:?}"),
            }
        }
        a.simple_query("UPDATE duty SET active = false WHERE id = 1").expect("first update");
        b.simple_query("UPDATE duty SET active = false WHERE id = 2").expect("second update");
        a.simple_query("COMMIT").expect("commit a");
        let second = b.simple_query("COMMIT");
        if level == "SERIALIZABLE" {
            assert_eq!(second.unwrap_err().sqlstate.code(), "40001");
        } else {
            second.expect("commit b");
        }
        match &a.simple_query(count).expect("read final count")[0].result {
            StatementResult::Rows { rows, .. } => assert_eq!(rows, &vec![vec![Datum::Int8(remaining)]]),
            other => panic!("expected final count: {other:?}"),
        }
    }
}

#[test]
fn update_default_uses_column_expressions_for_each_selected_row() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE d (id int PRIMARY KEY, v int DEFAULT 42, plain int, serial_no int GENERATED BY DEFAULT AS IDENTITY);
         INSERT INTO d (id, v, plain) VALUES (1, 9, 7), (2, 8, 7), (3, 6, 7)",
    ).expect("seed");
    s.simple_query("UPDATE d SET v = DEFAULT, plain = DEFAULT, serial_no = DEFAULT WHERE id < 3").expect("update");
    use Datum::{Int4, Null};
    match &s.simple_query("SELECT id, v, plain FROM d ORDER BY id").expect("rows")[0].result {
        StatementResult::Rows { rows, .. } => assert_eq!(rows, &vec![
            vec![Int4(1), Int4(42), Null],
            vec![Int4(2), Int4(42), Null],
            vec![Int4(3), Int4(6), Int4(7)],
        ]),
        other => panic!("expected rows: {other:?}"),
    }
    match &s.simple_query("SELECT serial_no FROM d ORDER BY serial_no").expect("identities")[0].result {
        StatementResult::Rows { rows, .. } => assert_eq!(rows, &vec![vec![Int4(3)], vec![Int4(4)], vec![Int4(5)]]),
        other => panic!("expected identities: {other:?}"),
    }
}

#[test]
fn update_tuple_default_takes_the_view_default_or_null() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE d (a int DEFAULT 1, b int DEFAULT 2);
         INSERT INTO d VALUES (5, 6);
         CREATE VIEW v AS SELECT b, a FROM d;
         ALTER VIEW v ALTER COLUMN b SET DEFAULT 30",
    ).expect("seed");
    s.simple_query("UPDATE v SET (b, a) = (DEFAULT, DEFAULT)").expect("update");
    match &s.simple_query("SELECT a, b FROM d").expect("rows")[0].result {
        StatementResult::Rows { rows, .. } => assert_eq!(rows, &vec![vec![Datum::Null, Datum::Int4(30)]]),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn whole_row_materializes_virtual_columns_and_preserves_nulls() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE g(a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL); INSERT INTO g VALUES (1),(NULL)")
        .expect("setup");
    let query = "SELECT r FROM g AS r ORDER BY a NULLS LAST";
    for expected in [1, 3] {
        if expected == 3 {
            s.simple_query("UPDATE g SET a = 3 WHERE a = 1").expect("update");
        }
        match &s.simple_query(query).expect("read")[0].result {
            StatementResult::Rows { columns, rows, .. } => {
                assert_ne!(columns[0].table_oid, 0);
                assert_eq!(columns[0].column_attnum, 0);
                assert_eq!(rows, &vec![
                    vec![Datum::Record(vec![Datum::Int4(expected), Datum::Int4(expected * 2)])],
                    vec![Datum::Record(vec![Datum::Null, Datum::Null])],
                ]);
            }
            other => panic!("expected rows: {other:?}"),
        }
    }
}

#[test]
fn virtual_whole_row_is_null_on_unmatched_side_of_join() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE g(a int, b int GENERATED ALWAYS AS (coalesce(a, 7)) VIRTUAL); INSERT INTO g VALUES (1)")
        .expect("setup");
    let query = "SELECT r FROM g AS l LEFT JOIN g AS r ON l.a = r.a + 1";
    match &s.simple_query(query).expect("join")[0].result {
        StatementResult::Rows { rows, .. } => assert_eq!(rows, &vec![vec![Datum::Null]]),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn each_extended_or_query_transaction_starts_when_its_own_statement_does() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", Default::default()).unwrap();
    s.simple_query("CREATE TABLE stamps (n timestamptz, c timestamptz)").unwrap();
    let insert = "INSERT INTO stamps VALUES (now(), clock_timestamp())";
    for _ in 0..2 {
        std::thread::sleep(std::time::Duration::from_millis(600));
        s.parse("", insert, &[]).unwrap();
        s.bind("", "", &[], &[], &[]).unwrap();
        s.execute("", 0).unwrap();
        s.sync().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(600));
        s.query(insert, &[]).unwrap();
    }
    let output = s.simple_query("SELECT bool_and(c - n < interval '500 ms') FROM stamps").unwrap();
    let pgarbor::StatementResult::Rows { rows, .. } = &output[0].result else { panic!("expected rows") };
    assert_eq!(rows[0][0], pgarbor_types::Datum::Bool(true));
}

#[test]
fn startup_options_outrank_stored_database_settings() {
    let db = Database::in_memory().expect("create");
    let mut admin = db.session("main", SessionOptions::default()).expect("session");
    admin.simple_query("ALTER DATABASE postgres SET extra_float_digits = 2").expect("database setting");
    let startup_gucs = vec![("extra_float_digits".to_string(), "0".to_string())];
    let mut s = db.session("main", SessionOptions { startup_gucs, ..SessionOptions::default() }).expect("session");
    s.simple_query("SET extra_float_digits = 3; RESET extra_float_digits").expect("reset");
    let out = s.simple_query("SHOW extra_float_digits").expect("show");
    assert!(matches!(&out[0].result, StatementResult::Rows { rows, .. } if rows == &vec![vec![Datum::Text("0".into())]]));
}

#[test]
fn explain_generic_plan_keeps_parameters_in_the_plan() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE generic_t(a int)").expect("setup");
    let out = s.simple_query("EXPLAIN (GENERIC_PLAN, COSTS OFF) SELECT * FROM generic_t WHERE a > $1").expect("explain");
    assert!(
        matches!(&out[0].result, StatementResult::Rows { rows, .. } if rows.iter().any(|r| matches!(&r[0], Datum::Text(t) if t.contains("$1")))),
        "{:?}",
        out[0].result
    );
}

#[test]
fn a_portal_runs_the_tree_parsed_at_parse_whatever_the_string_settings_are_by_then() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("BEGIN").expect("begin");
    s.parse("set", r"SET application_name = 'x\'", &[]).expect("parse");
    s.bind("p", "set", &[], &[], &[]).expect("bind");
    s.simple_query("SET standard_conforming_strings = off").expect("turn off");
    s.execute("p", 0).expect("execute");
    match &s.simple_query("SHOW application_name").expect("show")[0].result {
        StatementResult::Rows { rows, .. } => assert_eq!(rows, &vec![vec![Datum::Text(r"x\".into())]]),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn explain_needs_generic_plan_for_parameters_and_empty_reindex_schema_refuses_blocks() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let err = s.simple_query("EXPLAIN SELECT $1::int").expect_err("unbound parameter");
    assert_eq!(err.message, "there is no parameter $1");
    s.simple_query("CREATE SCHEMA empty_s").expect("setup");
    s.simple_query("REINDEX SCHEMA empty_s").expect("outside a block");
    s.simple_query("BEGIN").expect("begin");
    let err = s.simple_query("REINDEX SCHEMA empty_s").expect_err("in a block");
    assert_eq!(err.message, "REINDEX SCHEMA cannot run inside a transaction block");
}

#[test]
fn explain_verbose_names_the_window_of_each_window_call() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE window_t(a int)").expect("setup");
    let out = s.simple_query("EXPLAIN (VERBOSE, COSTS OFF) SELECT rank() OVER (ORDER BY a) FROM window_t").expect("explain");
    assert!(
        matches!(&out[0].result, StatementResult::Rows { rows, .. } if rows.iter().any(|r| matches!(&r[0], Datum::Text(t) if t.contains("rank() OVER w1")))),
        "{:?}",
        out[0].result
    );
}

#[test]
fn a_cursor_over_a_sample_scan_is_scrollable_only_with_scroll() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE sampled(a int); INSERT INTO sampled VALUES (1),(2),(3)").expect("setup");
    let sampled = "SELECT a FROM sampled TABLESAMPLE SYSTEM (100)";
    for query in [sampled.to_string(), format!("{sampled} WHERE a > 0"), format!("{sampled} UNION ALL SELECT a FROM sampled")] {
        s.simple_query(&format!("BEGIN; DECLARE c CURSOR FOR {query}; FETCH 2 FROM c")).expect("forward");
        let err = s.simple_query("FETCH BACKWARD 1 FROM c").unwrap_err();
        assert_eq!((err.sqlstate.code(), err.message.as_str()), ("55000", "cursor can only scan forward"), "{query}");
        s.simple_query("ROLLBACK").expect("rollback");
    }
    // A sort over the sample keeps its rows, and SCROLL asks for them to be kept.
    for declare in [format!("c CURSOR FOR {sampled} ORDER BY a"), format!("c SCROLL CURSOR FOR {sampled}")] {
        s.simple_query(&format!("BEGIN; DECLARE {declare}; FETCH 2 FROM c")).expect("forward");
        let out = s.simple_query("FETCH BACKWARD 1 FROM c").expect("backward");
        assert!(matches!(&out[0].result, StatementResult::Rows { rows, .. } if rows == &vec![vec![Datum::Int4(1)]]), "{declare}: {:?}", out[0].result);
        s.simple_query("ROLLBACK").expect("rollback");
    }
}

#[test]
fn simple_query_destroys_the_unnamed_prepared_statement() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.parse("", "select 1", &[]).expect("parse");
    s.sync().expect("sync");
    s.simple_query("select 2").expect("query");
    let error = s.bind("", "", &[], &[], &[]).expect_err("the statement is gone");
    assert_eq!(error.message, "unnamed prepared statement does not exist");
}

#[test]
fn sql_fetch_reads_a_protocol_portal() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("begin").expect("begin");
    s.parse("", "select * from generate_series(1, 5)", &[]).expect("parse");
    s.bind("p", "", &[], &[], &[]).expect("bind");
    s.execute("p", 2).expect("execute");
    let out = s.simple_query("fetch 2 from p").expect("fetch");
    match &out[0].result {
        StatementResult::Rows { rows, .. } => assert_eq!(rows, &[vec![Datum::Int4(3)], vec![Datum::Int4(4)]]),
        other => panic!("expected rows, got {other:?}"),
    }
    let error = s.simple_query("fetch backward 1 from p").expect_err("forward only");
    assert_eq!(error.message, "cursor can only scan forward");
}
