use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn invalid_statistics_target_is_checked_before_missing_object() {
    let db=Database::in_memory().unwrap();
    let mut s=session(&db,"main");
    let e=s.simple_query("ALTER STATISTICS IF EXISTS missing SET STATISTICS -2").unwrap_err();
    assert_eq!(e.sqlstate.code(), "22023");
}

#[test]
fn column_list_analyze_does_not_evaluate_unrelated_index_expression() {
    let db=Database::in_memory().unwrap();
    let mut s=session(&db,"main");
    execute(&mut s,"CREATE TABLE t(a int,b int); INSERT INTO t VALUES(1,1),(2,2)");
    execute(&mut s,"CREATE FUNCTION f(i int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT i'");
    execute(&mut s,"CREATE INDEX i ON t(f(a)) WHERE a>0");
    execute(&mut s,"CREATE OR REPLACE FUNCTION f(i int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT i/(i-i)'");
    execute(&mut s,"ANALYZE t(b)");
    assert_eq!(s.simple_query("ANALYZE t").unwrap_err().sqlstate.code(), "22012");
    // The predicate is evaluated even under a column list.
    execute(&mut s,"CREATE TABLE u(a int,b int); INSERT INTO u VALUES(1,1)");
    execute(&mut s,"CREATE FUNCTION g(i int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT i'");
    execute(&mut s,"CREATE INDEX j ON u(a) WHERE g(a)>0");
    execute(&mut s,"CREATE OR REPLACE FUNCTION g(i int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT i/(i-i)'");
    assert_eq!(s.simple_query("ANALYZE u(b)").unwrap_err().sqlstate.code(), "22012");
}

#[test]
fn analyze_preserves_old_partial_index_expression_stats_when_no_rows_qualify() {
    let db=Database::in_memory().unwrap();
    let mut s=session(&db,"main");
    execute(&mut s,"CREATE TABLE t(a int); INSERT INTO t VALUES(1),(2)");
    execute(&mut s,"CREATE INDEX i ON t((a+1)) WHERE a=1");
    execute(&mut s,"ANALYZE t");
    let sql = "SELECT avg_width FROM pg_stats WHERE tablename='i'";
    assert_eq!(rows(&mut s,sql),vec![vec![Datum::Int4(4)]]);
    execute(&mut s,"DELETE FROM t WHERE a=1");
    execute(&mut s,"ANALYZE t");
    assert_eq!(rows(&mut s,sql),vec![vec![Datum::Int4(4)]]);
}

#[test]
fn quoted_sql_procedure_defers_arbiter_inference_until_call() {
    let db=Database::in_memory().unwrap();
    let mut s=session(&db,"main");
    execute(&mut s,"CREATE TABLE t(id int)");
    execute(&mut s,"CREATE PROCEDURE f() LANGUAGE SQL AS 'INSERT INTO t VALUES(1) ON CONFLICT(id) DO NOTHING'");
    assert_eq!(s.simple_query("CALL f()").unwrap_err().sqlstate.code(), "42P10");
    execute(&mut s,"CREATE UNIQUE INDEX ON t(id)");
    execute(&mut s,"CALL f()");
    assert_eq!(rows(&mut s,"SELECT id FROM t"),vec![vec![Datum::Int4(1)]]);
}

#[test]
fn explicit_variadic_does_not_fall_back_to_composite_field() {
    let db=Database::in_memory().unwrap();
    let mut s=session(&db,"main");
    execute(&mut s,"CREATE TYPE r AS (x int)");
    assert_eq!(s.simple_query("SELECT x(VARIADIC ROW(1)::r)").unwrap_err().sqlstate.code(), "42883");
}

#[test]
fn unsupported_order_clause_is_after_qualified_column() {
    let db=Database::in_memory().unwrap();
    let mut s=session(&db,"main");
    execute(&mut s,"CREATE TABLE t(a int, \"order\" int)");
    let sql="UPDATE t SET a=t.order ORDER BY a";
    let e=s.simple_query(sql).unwrap_err();
    assert_eq!(e.sqlstate.code(), "42601");
    assert_eq!(e.position, Some(sql.find("ORDER BY").unwrap() as u32 + 1));
}

#[test]
fn stored_insert_coercion_keeps_its_assignment_cast() {
    let db=Database::in_memory().unwrap();
    let mut s=session(&db,"main");
    execute(&mut s,"CREATE TYPE pt AS (a int,b int)");
    execute(&mut s,"CREATE FUNCTION i2p(int) RETURNS pt LANGUAGE sql IMMUTABLE AS 'SELECT ROW($1,$1)::pt'");
    execute(&mut s,"CREATE CAST(int AS pt) WITH FUNCTION i2p(int) AS ASSIGNMENT");
    execute(&mut s,"CREATE TABLE dst(p pt)");
    execute(&mut s,"CREATE PROCEDURE f() LANGUAGE SQL BEGIN ATOMIC INSERT INTO dst SELECT 7; END");
    execute(&mut s,"DROP CAST(int AS pt)");
    execute(&mut s,"CALL f()");
    assert_eq!(rows(&mut s,"SELECT p::text FROM dst"),vec![vec![Datum::text("(7,7)")]]);
}

#[test]
fn routine_placeholder_setting_requires_single_value() {
    let db=Database::in_memory().unwrap();
    let mut s=session(&db,"main");
    let e=s.simple_query("CREATE FUNCTION f() RETURNS int LANGUAGE sql SET myapp.mode TO 'a','b' AS 'SELECT 1'").unwrap_err();
    assert_eq!(e.sqlstate.code(), "42601");
}

#[test]
fn routine_bodies_defer_named_arbiter_checks_until_execution() {
    let db=Database::in_memory().unwrap();
    let mut s=session(&db,"main");
    execute(&mut s,"CREATE TABLE t(a int, CONSTRAINT uq UNIQUE(a) DEFERRABLE)");
    execute(&mut s,"CREATE PROCEDURE p() LANGUAGE sql AS 'INSERT INTO t VALUES(1) ON CONFLICT ON CONSTRAINT uq DO NOTHING'");
    execute(&mut s,"CREATE PROCEDURE q() LANGUAGE sql BEGIN ATOMIC INSERT INTO t VALUES(2) ON CONFLICT ON CONSTRAINT uq DO NOTHING; END");
    for call in ["CALL p()","CALL q()"] {
        assert_eq!(s.simple_query(call).unwrap_err().sqlstate.code(), "55000");
    }
    execute(&mut s,"DROP PROCEDURE q()");
    execute(&mut s,"ALTER TABLE t DROP CONSTRAINT uq, ADD CONSTRAINT uq UNIQUE(a)");
    execute(&mut s,"CALL p()");
    assert_eq!(rows(&mut s,"SELECT a FROM t"),vec![vec![Datum::Int4(1)]]);
    let missing="CREATE PROCEDURE r() LANGUAGE sql AS 'INSERT INTO t VALUES(1) ON CONFLICT ON CONSTRAINT nope DO NOTHING'";
    assert_eq!(s.simple_query(missing).unwrap_err().sqlstate.code(), "42704");
}

#[test]
fn replacing_a_function_compares_effective_output_names() {
    let db=Database::in_memory().unwrap();
    let mut s=session(&db,"main");
    let create=|names: &str| format!("CREATE OR REPLACE FUNCTION f({names}) LANGUAGE sql AS $$SELECT 1, 'a'$$");
    execute(&mut s,&create("OUT integer, OUT label text"));
    execute(&mut s,&create("OUT column1 integer, OUT label text"));
    execute(&mut s,&create("OUT integer, OUT label text"));
    let e=s.simple_query(&create("OUT column2 integer, OUT label text")).unwrap_err();
    assert_eq!(e.sqlstate.code(), "42P13");
}

#[test]
fn routine_bodies_keep_insert_target_selectors() {
    let db=Database::in_memory().unwrap();
    let mut s=session(&db,"main");
    execute(&mut s,"CREATE TYPE ct AS (x int, y int[]); CREATE TABLE t(a int[], b int, c ct)");
    execute(&mut s,"CREATE FUNCTION f(v int) RETURNS void LANGUAGE sql BEGIN ATOMIC
        INSERT INTO t(a[v], b, a[3]) VALUES (1,2,3);
        INSERT INTO t(c.x, c.y[1]) VALUES (4,5), (6,7);
        INSERT INTO t(a[1:2], b) SELECT '{8,9}'::int[], 10;
    END");
    let def=rows(&mut s,"SELECT pg_get_functiondef('f'::regproc)");
    let Datum::Text(def)=&def[0][0] else { panic!("text expected") };
    for target in ["(a[f.v], b, a[3])","(c.x, c.y[1])","(a[1:2], b)"] {
        assert!(def.contains(&format!("INSERT INTO t {target}")), "{def}");
    }
    execute(&mut s,def);
    execute(&mut s,"SELECT f(2)");
    assert_eq!(rows(&mut s,"SELECT a::text, b, c::text FROM t ORDER BY b, c::text").len(), 4);
}

#[test]
fn statistics_source_may_have_column_aliases() {
    let db=Database::in_memory().unwrap();
    let mut s=session(&db,"main");
    execute(&mut s,"CREATE TABLE t(a int, b int)");
    execute(&mut s,"CREATE STATISTICS s1 ON a, b FROM t AS r(x, y)");
    execute(&mut s,"CREATE STATISTICS s2 ON a, b FROM ONLY (t) r(x)");
    let code=|s: &mut pgarbor::Session, sql: &str| s.simple_query(sql).unwrap_err().sqlstate.code().to_string();
    assert_eq!(code(&mut s,"CREATE STATISTICS s3 ON x, y FROM t AS r(x, y)"), "42703");
    assert_eq!(code(&mut s,"CREATE STATISTICS s4 ON a, b FROM generate_series(1,2) r(x)"), "0A000");
}

#[test]
fn paths_and_polygons_have_a_physical_size() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    assert_eq!(
        rows(&mut s, "SELECT pg_column_size('((0,0),(1,1))'::path), pg_column_size('((0,0),(1,1),(2,0))'::polygon)"),
        vec![vec![Datum::Int4(48), Datum::Int4(88)]]
    );
    execute(&mut s, "CREATE TABLE g(p path, q polygon)");
    execute(&mut s, "INSERT INTO g VALUES ('[(0,0),(1,1)]', '((0,0),(1,1),(2,0))')");
    // ANALYZE measures the stored values: short varlena headers, as PostgreSQL stores them.
    execute(&mut s, "ANALYZE g");
    assert_eq!(
        rows(&mut s, "SELECT avg_width FROM pg_stats WHERE tablename = 'g' ORDER BY attname"),
        vec![vec![Datum::Int4(45)], vec![Datum::Int4(85)]]
    );
}

#[test]
fn routine_bodies_defer_the_missing_constraint_index_until_execution() {
    let db=Database::in_memory().unwrap();
    let mut s=session(&db,"main");
    execute(&mut s,"CREATE TABLE t(a int CONSTRAINT positive CHECK(a>0))");
    execute(&mut s,"CREATE PROCEDURE p() LANGUAGE sql AS 'INSERT INTO t VALUES(1) ON CONFLICT ON CONSTRAINT positive DO NOTHING'");
    execute(&mut s,"CREATE PROCEDURE q() LANGUAGE sql BEGIN ATOMIC INSERT INTO t VALUES(2) ON CONFLICT ON CONSTRAINT positive DO NOTHING; END");
    for call in ["CALL p()","CALL q()","INSERT INTO t VALUES(1) ON CONFLICT ON CONSTRAINT positive DO NOTHING"] {
        assert_eq!(s.simple_query(call).unwrap_err().sqlstate.code(), "42809", "{call}");
    }
}

#[test]
fn routine_bodies_keep_returning_row_version_aliases() {
    let db=Database::in_memory().unwrap();
    let mut s=session(&db,"main");
    execute(&mut s,"CREATE TABLE t(n int); INSERT INTO t VALUES(1)");
    let cases=[
        ("f","UPDATE t SET n=n+1 RETURNING WITH (OLD AS before_row) before_row.n","RETURNING WITH (OLD AS before_row) before_row.n",1),
        ("g",r#"UPDATE t SET n=n+1 RETURNING WITH (OLD AS o, NEW AS "New R") o.n*100+"New R".n"#,r#"RETURNING WITH (OLD AS o, NEW AS "New R") "#,203),
        ("h","UPDATE t SET n=n+1 RETURNING WITH (OLD AS new, NEW AS old) new.n*100+old.n","RETURNING WITH (OLD AS new, NEW AS old) ",304),
        ("i","INSERT INTO t AS old VALUES(7) RETURNING WITH (OLD AS q) coalesce(q.n,0)+old.n","RETURNING WITH (OLD AS q) ",7),
        ("j","DELETE FROM t WHERE n=7 RETURNING WITH (NEW AS z) coalesce(z.n,0)+old.n","RETURNING WITH (NEW AS z) ",7),
        ("k","MERGE INTO t USING (VALUES(4)) v(x) ON t.n=v.x WHEN MATCHED THEN UPDATE SET n=5 RETURNING WITH (OLD AS a, NEW AS b) a.n*10+b.n","RETURNING WITH (OLD AS a, NEW AS b) ",45),
    ];
    for (name,body,printed,result) in cases {
        execute(&mut s,&format!("CREATE FUNCTION {name}() RETURNS int LANGUAGE sql BEGIN ATOMIC {body}; END"));
        let def=rows(&mut s,&format!("SELECT pg_get_functiondef('{name}()'::regprocedure)"));
        assert!(format!("{def:?}").contains(&printed.replace('"',"\\\"")), "{name}: {def:?}");
        assert_eq!(rows(&mut s,&format!("SELECT {name}()")),vec![vec![Datum::Int4(result)]], "{name}");
    }
}

#[test]
fn create_statistics_rejects_a_star_after_only() {
    let db=Database::in_memory().unwrap();
    let mut s=session(&db,"main");
    execute(&mut s,"CREATE TABLE t(a int,b int)");
    for sql in [
        "CREATE STATISTICS s ON a, b FROM ONLY t *",
        "CREATE STATISTICS s ON a, b FROM ONLY (t) *",
        "CREATE STATISTICS s ON a, b FROM ONLY t * AS x",
    ] {
        let e = s.simple_query(sql).unwrap_err();
        assert_eq!(e.sqlstate.code(), "42601", "{sql}");
        assert_eq!(e.message, "syntax error at or near \"*\"", "{sql}");
        assert_eq!(e.position, Some(sql.find('*').unwrap() as u32 + 1), "{sql}");
    }
    execute(&mut s,"CREATE STATISTICS s1 ON a, b FROM ONLY t");
    execute(&mut s,"CREATE STATISTICS s2 ON a, b FROM t * x");
}
