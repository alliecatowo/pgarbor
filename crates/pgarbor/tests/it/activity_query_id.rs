//! `pg_stat_activity.query_id` is set only while query identifiers are computed and activities are
//! tracked. PostgreSQL 18.6 answers `t`, `f`, `f` to the three probes below.

use pgarbor::Database;

#[test]
fn query_id_follows_compute_query_id_and_track_activities() {
    let db = Database::in_memory().expect("create");
    let mut session = db.connect().expect("session");
    let mut probe = |setup: &str| {
        session.simple_query(setup).expect("setting");
        let out = session
            .simple_query("SELECT (query_id IS NOT NULL)::text FROM pg_stat_activity WHERE pid = pg_backend_pid()")
            .expect("probe");
        format!("{:?}", out[0].rows)
    };
    assert!(probe("SET compute_query_id = on").contains("true"));
    assert!(probe("SET track_activities = off").contains("false"));
    assert!(probe("SET track_activities = on; SET compute_query_id = off").contains("false"));
}
