//! A VIRTUAL generated column of a table that UPDATE .. FROM or DELETE .. USING reads on the nullable side of an outer
//! join is NULL where the join finds no row (PostgreSQL 18.6).

use pgarbor_types::Datum;

#[test]
fn an_outer_join_beside_the_target_null_extends_virtual_columns() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = crate::support::session(&db, "main");
    for sql in [
        "CREATE TABLE g (a int, b int GENERATED ALWAYS AS (coalesce(a, 0) * 2) VIRTUAL)",
        "INSERT INTO g (a) VALUES (1), (2), (NULL)",
        "CREATE TABLE k (i int)",
        "INSERT INTO k VALUES (1), (3)",
        "CREATE TABLE upd (i int, y int)",
        "INSERT INTO upd VALUES (1, 0), (3, 0)",
    ] {
        crate::support::execute(&mut s, sql);
    }
    let int = Datum::Int4;
    let updated = "UPDATE upd SET y = coalesce(g.b, -1) FROM k LEFT JOIN g ON g.a = k.i WHERE k.i = upd.i \
                   RETURNING upd.i, y, g.b";
    let mut rows = crate::support::rows(&mut s, updated);
    rows.sort_by_key(|r| format!("{r:?}"));
    assert_eq!(rows, vec![vec![int(1), int(2), int(2)], vec![int(3), int(-1), Datum::Null]]);
    let deleted = "DELETE FROM upd USING k LEFT JOIN g ON g.a = k.i WHERE k.i = upd.i AND g.b IS NULL RETURNING upd.i";
    assert_eq!(crate::support::rows(&mut s, deleted), vec![vec![int(3)]]);
}
