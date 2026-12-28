//! `pg_stat_activity.query_id` is set only while query identifiers are computed and activities are
//! tracked. PostgreSQL 18.6 answers `t`, `f`, `f` to the three probes below.

use crate::support::rows;

#[test]
fn query_id_follows_compute_query_id_and_track_activities() {
    let (_db, mut s) = crate::support::open_main();
    let mut probe = |setup: &str| {
        s.simple_query(setup).expect("setting");
        let sql = "SELECT (query_id IS NOT NULL)::text FROM pg_stat_activity WHERE pid = pg_backend_pid()";
        format!("{:?}", rows(&mut s, sql))
    };
    assert!(probe("SET compute_query_id = on").contains("true"));
    assert!(probe("SET track_activities = off").contains("false"));
    assert!(probe("SET track_activities = on; SET compute_query_id = off").contains("false"));
}
