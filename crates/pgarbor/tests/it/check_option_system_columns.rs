//! View check options over system columns (expected values from PostgreSQL 18.6).
use pgarbor::Database;

use crate::support::{execute, seen, session};

#[test]
fn check_option_reads_stored_rows_and_refuses_routed_ones() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE u(a int)");
    execute(s, "CREATE VIEW v AS SELECT * FROM u WHERE xmin = pg_current_xact_id()::xid AND xmax = '0' WITH CHECK OPTION");
    execute(s, "INSERT INTO v VALUES (1)");
    // the view shows only rows of the running transaction, so a later statement finds none
    execute(s, "UPDATE v SET a = 2");
    assert_eq!(seen(s, "SELECT a FROM u"), "1");
    execute(s, "BEGIN");
    execute(s, "INSERT INTO v VALUES (5)");
    execute(s, "UPDATE v SET a = 6");
    execute(s, "COMMIT");
    assert_eq!(seen(s, "SELECT a FROM u ORDER BY 1"), "1; 6");
    execute(s, "CREATE TABLE pt(a int) PARTITION BY RANGE (a)");
    execute(s, "CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10)");
    execute(s, "CREATE VIEW pv AS SELECT * FROM pt WHERE xmin = xmin WITH CHECK OPTION");
    let refused = "0A000 cannot retrieve a system column in this context";
    assert_eq!(seen(s, "INSERT INTO pv VALUES (1)"), refused);
}
