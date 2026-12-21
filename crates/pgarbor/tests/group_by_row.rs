//! Anonymous records (`row(...)`) as grouping, DISTINCT and set-operation keys. Expected values were
//! taken from PostgreSQL 18.
mod support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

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
    // Enums order by declaration, through a subquery column and a whole-row reference.
    execute(&mut s, "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')");
    assert_eq!(
        rows(
            &mut s,
            "SELECT r::text FROM (SELECT DISTINCT row(m) AS r FROM \
             (VALUES ('happy'::mood),('sad'),('ok'),('sad')) t(m)) u ORDER BY u.r"
        ),
        ["(sad)", "(ok)", "(happy)"].map(|t| vec![Datum::Text(t.into())])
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
