//! RETURNING of `xmin` and its like for a row that an INSERT routes to a partition fails, as in PostgreSQL 18.6.

use crate::support;

use pgarbor::Database;
use support::{execute, rows, session};

#[test]
fn insert_into_a_partitioned_table_cannot_return_transaction_columns() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p (a int PRIMARY KEY) PARTITION BY LIST (a)");
    execute(&mut s, "CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1, 2)");
    for sql in [
        "INSERT INTO p VALUES (1) RETURNING xmin",
        "INSERT INTO p VALUES (1) RETURNING new.cmax",
        "MERGE INTO p USING (VALUES (1)) v(x) ON p.a = v.x WHEN NOT MATCHED THEN INSERT VALUES (v.x) RETURNING p.xmax",
    ] {
        let e = s.simple_query(sql).unwrap_err();
        assert_eq!(e.message, "cannot retrieve a system column in this context", "{sql}");
    }
    assert_eq!(rows(&mut s, "INSERT INTO p VALUES (1) RETURNING ctid, tableoid").len(), 1);
    assert_eq!(rows(&mut s, "UPDATE p SET a = 2 RETURNING xmin").len(), 1);

    // A partition that needs its rows converted has the columns; a move out of it into one that does not
    // loses them again.
    execute(&mut s, "CREATE TABLE p3 (q int, a int NOT NULL)");
    execute(&mut s, "ALTER TABLE p3 DROP COLUMN q");
    execute(&mut s, "ALTER TABLE p ATTACH PARTITION p3 FOR VALUES IN (3)");
    assert_eq!(rows(&mut s, "INSERT INTO p VALUES (3) RETURNING xmin").len(), 1);
    let e = s.simple_query("UPDATE p SET a = 1 WHERE a = 3 RETURNING xmin").unwrap_err();
    assert_eq!(e.message, "cannot retrieve a system column in this context");
}
