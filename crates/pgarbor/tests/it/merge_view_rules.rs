//! A MERGE into a view that has rules is refused before the view's columns are looked at, even when one of
//! them is a sub-query that a MERGE could not use.

use crate::support;

use pgarbor::Database;
use support::{execute, session};

#[test]
fn merge_into_view_with_rules_is_refused_first() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE base_p25(a int PRIMARY KEY, b text)");
    execute(&mut s, "CREATE VIEW v_p25 AS SELECT a, b, (SELECT 1) AS d FROM base_p25 WHERE a > 0");
    execute(
        &mut s,
        "CREATE RULE r_p25 AS ON INSERT TO v_p25 DO INSTEAD INSERT INTO base_p25 VALUES (new.a, new.b)",
    );
    let e = s
        .simple_query(
            "MERGE INTO v_p25 t USING (VALUES (1, 'x')) AS s(a,b) ON t.a = s.a \
             WHEN NOT MATCHED THEN INSERT VALUES (s.a, s.b)",
        )
        .unwrap_err();
    assert_eq!(e.message, "cannot execute MERGE on relation \"v_p25\"");
    assert_eq!(e.detail.as_deref(), Some("MERGE is not supported for relations with rules."));
}
