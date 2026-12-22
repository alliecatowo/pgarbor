use pgarbor::Database;
use pgarbor_types::Datum;
use crate::support::{execute, rows, session};

#[test]
fn prepared_statement_names_are_not_keyword_calls() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "PREPARE nullif(int) AS SELECT $1");
    assert_eq!(rows(&mut s, "EXECUTE nullif(3)").len(), 1);
    assert!(!rows(&mut s, "EXPLAIN EXECUTE nullif(3)").is_empty());
    execute(&mut s, "DEALLOCATE nullif; PREPARE nullif(int, int, int) AS SELECT $3");
    for sql in [
        "PREPARE coalesce() AS SELECT 1",
        "PREPARE coalesce(int) AS SELECT NULLIF(1)",
        "PREPARE p AS SELECT NULLIF(1)",
        "EXPLAIN EXECUTE p(NULLIF(1))",
    ] {
        let err = s.simple_query(sql).expect_err(sql);
        assert_eq!(err.sqlstate.code(), "42601", "{sql}");
    }
}

struct Output(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl pgarbor::CopyChannel for Output {
    fn start(&mut self, _direction: pgarbor::CopyDirection, _binary: bool, _columns: usize) -> pgarbor_common::Result<()> {
        Ok(())
    }
    fn read_chunk(&mut self) -> pgarbor_common::Result<Option<Vec<u8>>> {
        Ok(None)
    }
    fn write_chunk(&mut self, data: &[u8]) -> pgarbor_common::Result<()> {
        self.0.lock().expect("output").extend_from_slice(data);
        Ok(())
    }
}

#[test]
fn copy_query_keeps_the_overriding_clause_of_cte_inserts() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(id int GENERATED ALWAYS AS IDENTITY, v int)");
    let written = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    s.set_copy_channel(Some(Box::new(Output(written.clone()))));
    execute(&mut s, "COPY (WITH a AS (INSERT INTO t OVERRIDING SYSTEM VALUE VALUES (42, 1) RETURNING id), \
                                b AS (INSERT INTO t(id, v) OVERRIDING USER VALUE VALUES (99, 2) RETURNING id) \
                           SELECT a.id, b.id FROM a, b) TO STDOUT");
    assert_eq!(written.lock().expect("output").as_slice(), b"42\t1\n");
}

#[test]
fn inheritance_marker_precedes_an_alias_spelled_nullif() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(x int); INSERT INTO t VALUES (1)");
    for sql in ["SELECT x FROM t * nullif(x)", "SELECT x FROM public.t * coalesce(x)"] {
        assert_eq!(rows(&mut s, sql).len(), 1, "{sql}");
    }
    let err = s.simple_query("SELECT 1, x * nullif(x) FROM t").expect_err("one argument");
    assert_eq!(err.sqlstate.code(), "42601");
}

#[test]
fn copy_of_a_view_statement_counts_the_views_also_rules() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE b (id int)");
    execute(&mut s, "CREATE TABLE audit (x int)");
    execute(&mut s, "CREATE VIEW v AS SELECT * FROM b");
    execute(&mut s, "CREATE RULE r AS ON INSERT TO v DO ALSO INSERT INTO audit VALUES (new.id)");
    for sql in [
        "COPY (INSERT INTO v VALUES (1) RETURNING id) TO STDOUT",
        "COPY (INSERT INTO v OVERRIDING USER VALUE VALUES (1) RETURNING id) TO STDOUT",
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.sqlstate.code(), "0A000", "{sql}");
        assert_eq!(error.message, "DO ALSO rules are not supported for COPY", "{sql}");
    }
    assert_eq!(rows(&mut s, "SELECT * FROM b"), Vec::<Vec<Datum>>::new());
    // A rule that adds nothing leaves COPY its one query.
    execute(&mut s, "CREATE OR REPLACE RULE r AS ON INSERT TO v DO ALSO NOTHING");
    let written = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    s.set_copy_channel(Some(Box::new(Output(written.clone()))));
    execute(&mut s, "COPY (INSERT INTO v VALUES (2) RETURNING id) TO STDOUT");
    assert_eq!(written.lock().expect("output").as_slice(), b"2\n");
    assert_eq!(rows(&mut s, "SELECT * FROM b"), vec![vec![Datum::Int4(2)]]);
}

#[test]
fn on_conflict_update_computes_generated_columns_once() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION g(int) RETURNS int LANGUAGE plpgsql IMMUTABLE \
                     AS $$BEGIN RAISE NOTICE 'gen %', $1; RETURN $1 * 2; END$$");
    execute(&mut s, "CREATE TABLE t(id int PRIMARY KEY, a int, c int GENERATED ALWAYS AS (g(a)) STORED)");
    execute(&mut s, "INSERT INTO t VALUES (1, 1)");
    let results = s.simple_query("INSERT INTO t VALUES (1, 5) ON CONFLICT (id) DO UPDATE SET a = 7").expect("upsert");
    let notices: Vec<&str> = results.iter().flat_map(|r| r.notices.iter().map(|n| n.message.as_str())).collect();
    assert_eq!(notices, ["gen 5", "gen 7"]);
    assert_eq!(rows(&mut s, "SELECT a, c FROM t"), vec![vec![Datum::Int4(7), Datum::Int4(14)]]);
}

#[test]
fn an_enforced_check_does_not_merge_into_a_not_enforced_child_check() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p(a int)");
    execute(&mut s, "CREATE TABLE c(a int, CONSTRAINT k CHECK (a > 0) NOT ENFORCED) INHERITS (p)");
    for sql in [
        "ALTER TABLE p ADD CONSTRAINT k CHECK (a > 0)",
        "ALTER TABLE p ADD CONSTRAINT k CHECK (a > 0) NOT VALID",
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.sqlstate.code(), "42P17", "{sql}");
        assert_eq!(error.message, "constraint \"k\" conflicts with NOT ENFORCED constraint on relation \"c\"", "{sql}");
    }
    execute(&mut s, "ALTER TABLE p ADD CONSTRAINT k CHECK (a > 0) NOT ENFORCED");
    assert_eq!(
        rows(&mut s, "SELECT conenforced, coninhcount FROM pg_constraint WHERE conname = 'k' AND conrelid = 'c'::regclass"),
        vec![vec![Datum::Bool(false), Datum::Int2(1)]]
    );
}

#[test]
fn a_local_not_enforced_check_does_not_merge_with_an_enforced_inherited_one() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p(a int, CONSTRAINT k CHECK (a > 0))");
    let error = s
        .simple_query("CREATE TABLE c(a int, CONSTRAINT k CHECK (a > 0) NOT ENFORCED) INHERITS (p)")
        .expect_err("enforcement mismatch");
    assert_eq!(error.sqlstate.code(), "42P17");
    assert_eq!(error.message, "constraint \"k\" conflicts with NOT ENFORCED constraint on relation \"c\"");
    execute(&mut s, "CREATE TABLE d(a int, CONSTRAINT k CHECK (a > 0)) INHERITS (p)");
}

#[test]
fn a_plpgsql_call_writes_back_into_positional_parameters() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE PROCEDURE ip(INOUT a int) LANGUAGE plpgsql AS $$ BEGIN a := a + 1; END $$");
    execute(&mut s, "CREATE PROCEDURE w(INOUT x int) LANGUAGE plpgsql AS $$ BEGIN CALL ip($1); END $$");
    assert_eq!(rows(&mut s, "CALL w(1)"), vec![vec![Datum::Int4(2)]]);
    // An IN parameter is assignable too, and `$n` counts the OUT parameters.
    execute(&mut s, "CREATE PROCEDURE i(x int, INOUT r int) LANGUAGE plpgsql AS $$ BEGIN CALL ip($1); r := x; END $$");
    assert_eq!(rows(&mut s, "CALL i(5, NULL)"), vec![vec![Datum::Int4(6)]]);
    execute(&mut s, "CREATE PROCEDURE b(OUT o int, INOUT v int) LANGUAGE plpgsql AS $$ BEGIN v := 10; CALL ip($2); o := $2; END $$");
    assert_eq!(rows(&mut s, "CALL b(NULL, 1)"), vec![vec![Datum::Int4(11), Datum::Int4(11)]]);
    execute(&mut s, "CREATE PROCEDURE q(OUT o int) LANGUAGE plpgsql AS $$ BEGIN o := 3; CALL ip($1); END $$");
    assert_eq!(rows(&mut s, "CALL q(NULL)"), vec![vec![Datum::Int4(4)]]);
    execute(
        &mut s,
        "CREATE FUNCTION f(OUT o int, a int, OUT p text) LANGUAGE plpgsql AS $$ DECLARE z ALIAS FOR $3; BEGIN o := $2 + 1; z := 'z'; CALL ip($1); END $$",
    );
    assert_eq!(rows(&mut s, "SELECT * FROM f(5)"), vec![vec![Datum::Int4(7), Datum::Text("z".into())]]);
}

#[test]
fn prepare_parameter_type_errors_point_past_comments() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "PREPARE p(/* note */ nonexistent_type) AS SELECT $1",
        "PREPARE p(int, -- c, (\n  /* a /* nested */ , */ nonexistent_type) AS SELECT $1",
        "PREPARE /* (x, */ p(nonexistent_type) AS SELECT $1",
        "PREPARE \"(,\"(numeric(4, 2), nonexistent_type) AS SELECT $1",
        // The body has an operator that a comment ends, with a quote inside the comment.
        "PREPARE p(nonexistent_type) AS SELECT ~/*'*/ 1",
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        let at = sql.find("nonexistent_type").expect("type") as u32 + 1;
        assert_eq!(error.position, Some(at), "{sql}");
    }
}
