//! Whole rows and `tableoid` of the tables that a data-modifying statement joins, with an outer join that has no row for
//! them too. Results are those of PostgreSQL 18.6.
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

const TABLES: &str = "
    CREATE TABLE t (id int, v text);
    INSERT INTO t VALUES (1, 'a'), (2, 'b');
    CREATE TABLE w (id int PRIMARY KEY, z text);
    INSERT INTO w VALUES (1, 'w1'), (2, 'w2'), (3, 'w3');
    CREATE TABLE p (id int, v text) PARTITION BY RANGE (id);
    CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);
    CREATE TABLE p2 (v text, id int);
    ALTER TABLE p ATTACH PARTITION p2 FOR VALUES FROM (10) TO (20);
    INSERT INTO p VALUES (1, 'a'), (2, 'b'), (11, 'c')";

#[test]
fn statements_read_whole_rows_and_the_table_of_a_row() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, TABLES);
    for (query, expected) in [
        (
            "UPDATE w SET z = tableoid::regclass || w::text WHERE id = 1 RETURNING ROW(w, tableoid::regclass)::text",
            r#"("(1,""w(1,w1)"")",w)"#,
        ),
        (
            "UPDATE p SET v = tableoid::regclass || p::text RETURNING ROW(tableoid::regclass, p, old)::text",
            r#"(p1,"(1,""p1(1,a)"")","(1,a)") (p1,"(2,""p1(2,b)"")","(2,b)") (p2,"(11,""p2(11,c)"")","(11,c)")"#,
        ),
        (
            "UPDATE w SET z = p.tableoid::regclass || p::text FROM p WHERE p.id = w.id RETURNING ROW(w, p, p.tableoid::regclass, p.ctid)::text",
            r#"("(1,""p1(1,a)"")","(1,a)",p1,"(0,1)") ("(2,""p1(2,b)"")","(2,b)",p1,"(0,2)")"#,
        ),
        (
            "UPDATE w SET z = coalesce(t2::text, 'none') FROM t LEFT JOIN t t2 ON t2.id = t.id + 1 WHERE t.id = w.id RETURNING ROW(w, t2, t2.tableoid IS NULL)::text",
            r#"("(1,""(2,b)"")","(2,b)",f) ("(2,none)",,t)"#,
        ),
        (
            "UPDATE w SET z = q::text FROM t LEFT JOIN (SELECT id, v || '?' AS v FROM t) q ON q.id = t.id + 1 WHERE t.id = w.id RETURNING ROW(w, q)::text",
            r#"("(1,""(2,b?)"")","(2,b?)") ("(2,)",)"#,
        ),
        (
            "UPDATE w SET z = (SELECT t::text || w.tableoid::regclass) FROM t WHERE t.id = w.id RETURNING ROW((SELECT t), (SELECT w))::text",
            r#"("(1,a)","(1,""(1,a)w"")") ("(2,b)","(2,""(2,b)w"")")"#,
        ),
        (
            "UPDATE w SET (id, z) = (SELECT t.id, t::text) FROM t WHERE t.id = w.id RETURNING z",
            "(1,a) (2,b)",
        ),
        (
            "DELETE FROM w USING p WHERE p.id = w.id RETURNING ROW(w, p, p.tableoid::regclass, w.tableoid::regclass)::text",
            r#"("(1,w1)","(1,a)",p1,w) ("(2,w2)","(2,b)",p1,w)"#,
        ),
        (
            "MERGE INTO w USING t ON t.id = w.id WHEN MATCHED THEN UPDATE SET z = t::text || w::text || t.tableoid::regclass WHEN NOT MATCHED BY SOURCE THEN UPDATE SET z = 'gone' RETURNING ROW(merge_action(), t, w, t.tableoid::regclass)::text",
            r#"(UPDATE,"(1,a)","(1,""(1,a)(1,w1)t"")",t) (UPDATE,"(2,b)","(2,""(2,b)(2,w2)t"")",t) (UPDATE,,"(3,gone)",)"#,
        ),
        (
            "MERGE INTO w USING (SELECT id + 1 AS id, v FROM t) q ON q.id = w.id WHEN MATCHED AND q.v = 'a' THEN UPDATE SET z = q::text WHEN MATCHED THEN DELETE WHEN NOT MATCHED BY SOURCE THEN UPDATE SET z = 'none' RETURNING ROW(merge_action(), q, w)::text",
            r#"(DELETE,"(3,b)","(3,w3)") (UPDATE,"(2,a)","(2,""(2,a)"")") (UPDATE,,"(1,none)")"#,
        ),
        (
            "MERGE INTO w USING p ON p.id = w.id WHEN NOT MATCHED THEN INSERT VALUES (p.id, p::text) WHEN MATCHED AND p.tableoid = 'p1'::regclass THEN UPDATE SET z = p.tableoid::regclass RETURNING ROW(p, p.tableoid::regclass, w)::text",
            r#"("(1,a)",p1,"(1,p1)") ("(11,c)",p2,"(11,""(11,c)"")") ("(2,b)",p1,"(2,p1)")"#,
        ),
        (
            "MERGE INTO p USING w ON p.id = w.id WHEN MATCHED THEN UPDATE SET v = p.tableoid::regclass || p::text || w::text WHEN NOT MATCHED THEN INSERT VALUES (w.id, w::text) RETURNING ROW(p, w)::text",
            r#"("(1,""p1(1,a)(1,w1)"")","(1,w1)") ("(2,""p1(2,b)(2,w2)"")","(2,w2)") ("(3,""(3,w3)"")","(3,w3)")"#,
        ),
        (
            "INSERT INTO w VALUES (1, 'new'), (4, 'w4') ON CONFLICT (id) DO UPDATE SET z = w::text || excluded::text RETURNING w::text",
            r#"(1,"(1,w1)(1,new)") (4,w4)"#,
        ),
    ] {
        execute(&mut s, "BEGIN");
        let mut returned: Vec<String> = Vec::new();
        for row in rows(&mut s, query) {
            match row.as_slice() {
                [Datum::Text(text)] => returned.push(text.to_string()),
                other => panic!("expected one text column from {query}: {other:?}"),
            }
        }
        returned.sort();
        assert_eq!(returned.join(" "), expected, "{query}");
        execute(&mut s, "ROLLBACK");
    }
}
