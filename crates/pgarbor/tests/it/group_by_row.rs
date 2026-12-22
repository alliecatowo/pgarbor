//! Anonymous records (`row(...)`) as grouping, DISTINCT and set-operation keys. Expected values were
//! taken from PostgreSQL 18.

use pgarbor::Database;
use pgarbor_types::Datum;
use crate::support::{execute, rows, session};

#[test]
fn anonymous_records_group_and_deduplicate() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let text = |t: &str| Datum::Text(t.into());

    assert_eq!(
        rows(
            &mut s,
            "SELECT row(a,b)::text, count(*) FROM (VALUES (2,'x'),(1,'y'),(2,'x'),(NULL,NULL)) t(a,b) \
             GROUP BY row(a,b) ORDER BY row(a,b)"
        ),
        vec![
            vec![text("(1,y)"), Datum::Int8(1)],
            vec![text("(2,x)"), Datum::Int8(2)],
            vec![text("(,)"), Datum::Int8(1)],
        ]
    );
    // NULL fields group together; values that differ only in scale are equal.
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) FROM (VALUES (1.0,NULL::int[]),(1.00,NULL),(1.0,'{1}')) t(a,b) \
             GROUP BY row(a,b) ORDER BY 1"
        ),
        vec![vec![Datum::Int8(1)], vec![Datum::Int8(2)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT count(DISTINCT row(a, row(a))) FROM (VALUES (1),(1),(2)) t(a)"),
        vec![vec![Datum::Int8(2)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT row(1,'a')::text UNION SELECT row(1,'a')::text").len(),
        1
    );
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM (SELECT row(1,2) UNION SELECT row(1,2)) u"),
        vec![vec![Datum::Int8(1)]]
    );
    // -0 equals 0 and NaN equals NaN.
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) FROM (VALUES ('0'::float8), ('-0'), ('NaN'), ('NaN')) t(f) GROUP BY row(f) ORDER BY row(f)"
        ),
        vec![vec![Datum::Int8(2)], vec![Datum::Int8(2)]]
    );
}

/// Field types come from the query, not the values, so each field compares as its own type does.
#[test]
fn anonymous_record_fields_keep_their_declared_types() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let one = vec![vec![Datum::Int8(1)]];
    let count = |s: &mut pgarbor::Session, from: &str| rows(s, &format!("SELECT count(*) FROM {from}"));

    // bpchar ignores trailing spaces, also in arrays; text does not.
    assert_eq!(
        count(&mut s, "(SELECT DISTINCT row(c) FROM (VALUES ('a'::char(3)),('a'::char(5))) t(c)) u"),
        one
    );
    assert_eq!(
        count(&mut s, "(SELECT DISTINCT row(c) FROM (VALUES (ARRAY['a'::char(3)]),(ARRAY['a'::char(5)])) t(c)) u"),
        one
    );
    assert_eq!(
        count(&mut s, "(SELECT DISTINCT row(c) FROM (VALUES ('a'::text),('a ')) t(c)) u"),
        vec![vec![Datum::Int8(2)]]
    );
    // Empty arrays built in different ways are one value.
    assert_eq!(
        count(&mut s, "(SELECT row('{}'::int[]) UNION SELECT row(ARRAY[]::int[])) u"),
        one
    );
    // Enum fields are keys, through a subquery column and a whole-row reference.
    execute(&mut s, "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')");
    assert_eq!(
        count(&mut s, "(SELECT DISTINCT row(m) FROM (VALUES ('happy'::mood),('sad'),('ok'),('sad')) t(m)) u"),
        vec![vec![Datum::Int8(3)]]
    );
    assert_eq!(
        count(&mut s, "(SELECT DISTINCT q FROM (SELECT a FROM (VALUES (1),(1),(2)) t(a)) q) u"),
        vec![vec![Datum::Int8(2)]]
    );
    // Whole rows of joined subqueries and VALUES carry their columns' types too.
    for from in [
        "(SELECT * FROM (VALUES (1,'a'::char(2))) a(id,x) JOIN (VALUES (1,2)) b(id,y) USING (id)) q",
        "(VALUES (1,'a'),(1,'a')) q(a,b)",
    ] {
        assert_eq!(count(&mut s, &format!("(SELECT DISTINCT q FROM {from}) u")), one, "{from}");
    }
    // Records of different column types are not silently compared as one type.
    for sql in [
        "SELECT row(1::int4) UNION SELECT row(1::int8)",
        "SELECT row(1, row(2,3)) UNION SELECT row(1, row(2), 3)",
    ] {
        assert!(s.simple_query(sql).is_err(), "{sql}");
    }
}

#[test]
fn whole_row_keys_follow_the_range_output_order() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) FROM
               (SELECT label, b.id, a.id AS a_id
                FROM (VALUES (1,'x'::char(3)),(1,'x'::char(3)),(2,'y'::char(3))) a(id,label)
                JOIN (VALUES (1),(2)) b(id) ON a.id = b.id) q
             GROUP BY q ORDER BY count(*)"
        ),
        vec![vec![Datum::Int8(1)], vec![Datum::Int8(2)]]
    );
}

#[test]
fn grouping_nested_records_rejects_json_fields() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let result = s.simple_query(
        "SELECT count(*) FROM (VALUES ('1'::json), ('2'::json)) t(j) GROUP BY row(row(j))",
    );
    assert_eq!(result.err().map(|err| err.sqlstate), Some(pgarbor_common::SqlState::UNDEFINED_FUNCTION));
}

/// Joins and `IN` compare records with their `=` operator, never by grouping keys.
#[test]
fn record_joins_and_sublinks_use_the_comparison_operator() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION f(int) RETURNS record LANGUAGE sql AS 'select row($1,2)'");
    for left in ["row(x,2)", "f(x)"] {
        for sql in [
            format!(
                "SELECT count(*) FROM (SELECT {left} AS a FROM (VALUES (1),(2)) t(x)) l \
                 JOIN (SELECT row(y,2) AS b FROM (VALUES (1)) u(y)) r ON a = b"
            ),
            format!("SELECT count(*) FROM (VALUES (1),(2)) t(x) WHERE {left} IN (SELECT row(1,2))"),
        ] {
            // PostgreSQL splits a written row constructor into one operand per field.
            if sql.contains("WHERE row(") {
                let error = s.simple_query(&sql).expect_err(&sql);
                assert_eq!(error.sqlstate, pgarbor_common::SqlState::SYNTAX_ERROR, "{sql}");
                assert_eq!(error.message, "subquery has too few columns", "{sql}");
                continue;
            }
            assert_eq!(rows(&mut s, &sql), vec![vec![Datum::Int8(1)]], "{sql}");
        }
    }
}

/// Grouping by declared types does not depend on the grouping strategy.
#[test]
fn records_group_by_declared_type_without_hash_aggregation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "SET enable_hashagg = off");
    let sql = "SELECT count(*) FROM (VALUES ('a'::char(3), 1), ('a'::char(5), 1), ('b', 1)) t(c, n) \
               GROUP BY row(c, n) ORDER BY 1";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Int8(1)], vec![Datum::Int8(2)]]);
}

/// Composite fields compare by their declared types, also inside an array of a shaped record.
#[test]
fn composite_array_fields_group_by_declared_type() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE c AS (a char(3)[])");
    for key in ["v", "row(v)"] {
        let sql = format!(
            "SELECT count(*) FROM (SELECT DISTINCT {key} FROM \
             (VALUES (row(ARRAY['a'])::c), (row(ARRAY['a '])::c)) t(v)) u"
        );
        assert_eq!(rows(&mut s, &sql), vec![vec![Datum::Int8(1)]], "{key}");
    }
}

/// Whole rows of a table with a dropped and a virtual column.
#[test]
fn whole_row_of_a_table_with_dropped_and_virtual_columns() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int, gone int, b char(3), v int GENERATED ALWAYS AS (a+1) VIRTUAL)");
    execute(&mut s, "ALTER TABLE t DROP gone");
    execute(&mut s, "INSERT INTO t(a,b) VALUES (1,'x'),(1,'x')");
    for from in ["t", "(SELECT * FROM t) t"] {
        let sql = format!("SELECT count(*) FROM (SELECT DISTINCT t FROM {from}) u");
        assert_eq!(rows(&mut s, &sql), vec![vec![Datum::Int8(1)]], "{from}");
    }
}

/// The record typmod is internal: clients see -1, and no relation can store it.
#[test]
fn record_typmods_are_not_exported() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in ["SELECT row(1,2)", "SELECT ARRAY[row(1,2)]"] {
        let out = s.simple_query(sql).unwrap();
        let pgarbor::StatementResult::Rows { columns, .. } = &out[0].result else { panic!("no rows: {sql}") };
        assert_eq!(columns[0].type_mod, -1, "{sql}");
    }
    assert!(s.simple_query("CREATE VIEW w AS SELECT row(1,2) AS r").is_err());
}

/// A whole row has the same columns as the range item that emits it.
#[test]
fn whole_rows_of_functions_and_other_range_items_are_keys() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE FUNCTION g(OUT x int, OUT y char(2)) RETURNS SETOF record LANGUAGE sql AS \
         $$ VALUES (1,'a'::char(2)),(1,'a'::char(2)) $$",
    );
    for (from, q, count) in [
        ("g()", "g", 1),
        ("generate_series(1,2) WITH ORDINALITY q", "q", 2),
        ("g() WITH ORDINALITY q", "q", 2),
        ("generate_series(1,2) q", "q", 2),
        ("unnest(ARRAY[1,1], ARRAY['a','a']) q", "q", 1),
        ("(SELECT 1 AS n, 'a' AS m) q", "q", 1),
    ] {
        let sql = format!("SELECT count(*) FROM (SELECT DISTINCT {q} FROM {from}) u");
        assert_eq!(rows(&mut s, &sql), vec![vec![Datum::Int8(count)]], "{sql}");
    }
}

/// The internal typmod does not reach type names or prepared-statement metadata.
#[test]
fn record_type_names_carry_no_typmod() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    assert_eq!(
        rows(&mut s, "SELECT pg_typeof(row(1,2))::text, pg_typeof(ARRAY[row(1,2)])::text"),
        vec![vec![Datum::Text("record".into()), Datum::Text("record[]".into())]]
    );
    execute(&mut s, "PREPARE p AS SELECT row(1,2)");
    assert_eq!(
        rows(&mut s, "SELECT result_types::text FROM pg_prepared_statements"),
        vec![vec![Datum::Text("{record}".into())]]
    );
    let out = s.simple_query("EXECUTE p").unwrap();
    let pgarbor::StatementResult::Rows { columns, .. } = &out[0].result else { panic!("no rows") };
    assert_eq!(columns[0].type_mod, -1);
}

/// Each session names record shapes in its own registry, also inside SQL run by functions.
#[test]
fn record_shapes_belong_to_a_session() {
    let db = Database::in_memory().unwrap();
    let mut first = session(&db, "main");
    execute(
        &mut first,
        "CREATE FUNCTION n() RETURNS bigint LANGUAGE plpgsql AS \
         $$ BEGIN RETURN (SELECT count(*) FROM (SELECT DISTINCT row(x) FROM (VALUES (1),(1)) t(x)) u); END $$",
    );
    execute(&mut first, "PREPARE p AS SELECT DISTINCT row(1,2)");
    let mut second = session(&db, "main");
    for s in [&mut first, &mut second] {
        assert_eq!(rows(s, "SELECT n()"), vec![vec![Datum::Int8(1)]]);
    }
    assert_eq!(rows(&mut first, "EXECUTE p").len(), 1);
}

#[test]
fn anonymous_records_order_enum_fields_by_enum_order() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE mood AS ENUM ('sad','ok','happy')");
    let text = |t: &str| vec![Datum::Text(t.into())];
    assert_eq!(
        rows(&mut s, "SELECT DISTINCT row(m)::text, row(m) FROM (VALUES ('happy'::mood),('sad'),('ok')) t(m) ORDER BY 2")
            .into_iter()
            .map(|r| vec![r[0].clone()])
            .collect::<Vec<_>>(),
        vec![text("(sad)"), text("(ok)"), text("(happy)")]
    );
}

#[test]
fn arrays_of_anonymous_records_compare_enum_fields_by_sort_order() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE e AS ENUM ('z','a')");
    assert_eq!(
        rows(&mut s, "SELECT array[row('z'::e)] < array[row('a'::e)]"),
        vec![vec![Datum::Bool(true)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT x::text AS s FROM (VALUES (array[row('a'::e)]), (array[row('z'::e)])) t(x) ORDER BY x"),
        vec![vec![Datum::Text("{(z)}".into())], vec![Datum::Text("{(a)}".into())]]
    );
}

#[test]
fn a_parenthesized_empty_array_takes_the_type_of_its_cast() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "SELECT (ARRAY[])::int[], ((ARRAY[]))::int[], CAST((ARRAY[]) AS int[])");
    execute(&mut s, "SELECT 1 = 1 AND (ARRAY[])::int[] = '{}', coalesce((ARRAY[])::int[])");
}
