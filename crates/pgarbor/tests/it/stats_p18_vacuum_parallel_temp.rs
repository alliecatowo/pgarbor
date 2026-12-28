//! PostgreSQL 18.6: VACUUM with PARALLEL n > 0 on a temporary table warns and vacuums it serially.
use crate::support;
use support::execute;

#[test]
fn parallel_vacuum_of_temporary_table_warns_and_runs_serially() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TEMPORARY TABLE tmp (a int PRIMARY KEY)");
    execute(&mut s, "CREATE INDEX tmp_idx1 ON tmp (a)");
    let out = s.simple_query("VACUUM (PARALLEL 1, FULL FALSE) tmp").unwrap();
    let notices: Vec<_> = out.iter().flat_map(|st| &st.notices).map(|n| n.message.as_str()).collect();
    assert_eq!(
        notices,
        ["disabling parallel option of vacuum on \"tmp\" --- cannot vacuum temporary tables in parallel"]
    );
    let out = s.simple_query("VACUUM (PARALLEL 0, FULL TRUE) tmp").unwrap();
    assert!(out.iter().all(|st| st.notices.is_empty()));
}
