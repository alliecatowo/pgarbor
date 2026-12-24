//! `pg_stat_reset_subscription_stats` sets `stats_reset` in `pg_stat_subscription_stats`; PostgreSQL
//! 18.6 shows NULL before the first reset and refuses OID 0 with 22023.

use pgarbor::Database;

#[test]
fn resetting_subscription_statistics_records_the_time() {
    let db = Database::in_memory().expect("create");
    let mut s = db.connect().expect("session");
    s.simple_query("CREATE SUBSCRIPTION sub CONNECTION 'dbname=none' PUBLICATION p WITH (connect = false, slot_name = NONE)")
        .expect("subscription");
    let mut unset = |sql: &str| {
        s.simple_query(sql).expect("reset");
        let out = s.simple_query("SELECT (stats_reset IS NULL)::text FROM pg_stat_subscription_stats").expect("view");
        format!("{:?}", out[0].rows)
    };
    assert!(unset("SELECT 1").contains("true"));
    assert!(unset("SELECT pg_stat_reset_subscription_stats(oid) FROM pg_subscription").contains("false"));
    let error = s.simple_query("SELECT pg_stat_reset_subscription_stats(0)").expect_err("OID 0");
    assert_eq!(error.message, "invalid subscription OID 0");
}
