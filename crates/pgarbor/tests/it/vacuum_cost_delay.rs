//! VACUUM with a cost-based delay, and the index build phase names. The values are from PostgreSQL 18.7.
//!
//! PostgreSQL 18.7 sleeps for the cost delay of a plain VACUUM (more than a second for the case below);
//! PGArbor has no cost-based delay to apply, so the same VACUUM returns at once.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use std::time::{Duration, Instant};
use support::*;

#[test]
fn vacuum_with_cost_delay_settings_does_not_sleep() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(
        "SET vacuum_cost_delay = 10;
         SET vacuum_cost_limit = 1;
         CREATE TABLE cd(id int, w text) WITH (autovacuum_enabled = off);
         INSERT INTO cd SELECT g, repeat('x', 200) FROM generate_series(1, 2000) g;
         DELETE FROM cd",
    )
    .expect("setup");
    let started = Instant::now();
    s.simple_query("VACUUM cd").expect("vacuum");
    // PostgreSQL 18.7 spends more than a second in the delay here; the work itself is far below that.
    assert!(started.elapsed() < Duration::from_secs(1), "VACUUM took {:?}", started.elapsed());
}

#[test]
fn index_build_phase_names_of_btree_and_gin() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let name = |s: &mut Session, sql: &str| match rows(s, sql).into_iter().next().and_then(|r| r.into_iter().next()) {
        Some(Datum::Text(t)) => Some(t.to_string()),
        _ => None,
    };
    // `SELECT pg_indexam_progress_phasename(403, 2)` is 'scanning table' (btree, am OID 403).
    assert_eq!(name(&mut s, "SELECT pg_indexam_progress_phasename(403, 2)").as_deref(), Some("scanning table"));
    assert_eq!(name(&mut s, "SELECT pg_indexam_progress_phasename(2742, 6)").as_deref(), Some("merging tuples"));
    // Hash (405) reports no phase names, and phase 9 is not a btree phase.
    assert_eq!(name(&mut s, "SELECT pg_indexam_progress_phasename(405, 2)"), None);
    assert_eq!(name(&mut s, "SELECT pg_indexam_progress_phasename(403, 9)"), None);
}
