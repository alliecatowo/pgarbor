//! A GiST search compares bounding boxes, which leaves out points with a NaN coordinate that the operator
//! itself accepts. The results are those of PostgreSQL 18.7.
use pgarbor::{Database, SessionOptions};

#[test]
fn a_gist_scan_leaves_out_what_its_box_test_does() {
    let db = Database::in_memory().expect("database");
    let mut session = db.session("main", SessionOptions::default()).expect("session");
    session
        .simple_query(
            "CREATE TABLE g(id int, p point); \
             INSERT INTO g VALUES (1,'(1,1)'), (2,'(NaN,1)'), (3,'(NaN,NaN)'), (4,'(3,NaN)'); \
             CREATE INDEX gp ON g USING gist(p)",
        )
        .expect("setup");
    let polygon = "p <@ polygon '((0,0),(0,100),(100,100),(50,50),(100,0))'";
    let same = "p ~= point '(NaN,1)'";
    let off = [
        ("SET enable_indexscan = off; SET enable_indexonlyscan = off; SET enable_bitmapscan = off", [(polygon, "1,3,4"), (same, "2")]),
        ("RESET ALL; SET enable_seqscan = off; SET enable_bitmapscan = off", [(polygon, "1"), (same, "")]),
        ("RESET ALL; SET enable_seqscan = off; SET enable_indexscan = off; SET enable_indexonlyscan = off", [(polygon, "1"), (same, "")]),
    ];
    for (settings, cases) in off {
        session.simple_query(settings).expect("settings");
        for (condition, expected) in cases {
            for column in ["id", "p"] {
                // `count` reads the index alone, `id` the table too.
                let sql = if column == "id" {
                    format!("SELECT coalesce(string_agg(id::text, ',' ORDER BY id), '') FROM g WHERE {condition}")
                } else {
                    format!("SELECT count(*)::text FROM g WHERE {condition}")
                };
                let want = if column == "id" {
                    expected.to_owned()
                } else {
                    expected.split(',').filter(|s| !s.is_empty()).count().to_string()
                };
                let rows = format!("{:?}", session.simple_query(&sql).expect("query"));
                assert!(rows.contains(&format!("Text(\"{want}\")")), "{settings}: {sql}: {rows}");
            }
        }
    }
}
