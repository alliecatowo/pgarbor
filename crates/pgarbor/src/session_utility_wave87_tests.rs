//! End-to-end tests for Wave 87: `timezone_abbreviations` (incl. `Australia` `SAT` precedence
//! over day-of-week token and sorted `pg_timezone_abbrevs_abbrevs()`), `track_activity_query_size`
//! UTF-8 truncation across cached simple-query hits, `log_recovery_conflict_waits` boolean parsing,
//! `log_startup_progress_interval`, `track_cost_delay_timing`, `track_wal_io_timing`, and vacuum
//! cutoff GUCs.
use std::sync::{Arc, Mutex};

use pgarbor_common::Result;

use super::scalar_text;
use crate::{Database, OpenOptions, SessionOptions};

#[test]
fn wave87_timezone_abbreviations_activity_truncation_and_obs_e2e() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;

    // 1. Default timezone_abbreviations: IST = +02:00 (Israel), EST = -05:00.
    assert_eq!(
        scalar_text(&mut s, "SELECT ('2026-01-01 00:00 IST'::timestamptz AT TIME ZONE 'UTC')::text")?,
        "2025-12-31 22:00:00"
    );
    assert_eq!(
        scalar_text(&mut s, "SELECT ('2026-01-01 00:00 EST'::timestamptz AT TIME ZONE 'UTC')::text")?,
        "2026-01-01 05:00:00"
    );

    // 2. India: IST = +05:30.
    s.simple_query("SET timezone_abbreviations = 'India';")?;
    assert_eq!(
        scalar_text(&mut s, "SELECT ('2026-01-01 00:00 IST'::timestamptz AT TIME ZONE 'UTC')::text")?,
        "2025-12-31 18:30:00"
    );
    assert_eq!(
        scalar_text(&mut s, "SELECT utc_offset::text FROM pg_timezone_abbrevs WHERE abbrev = 'IST'")?,
        "05:30:00"
    );

    // 3. Australia: EST = +10:00, CST = +09:30, EAST = +10:00, SAT = +09:30 (wins over Saturday!).
    s.simple_query("SET timezone_abbreviations = 'Australia';")?;
    assert_eq!(
        scalar_text(&mut s, "SELECT ('2026-01-01 00:00 EST'::timestamptz AT TIME ZONE 'UTC')::text")?,
        "2025-12-31 14:00:00"
    );
    assert_eq!(
        scalar_text(&mut s, "SELECT ('2026-01-01 00:00 CST'::timestamptz AT TIME ZONE 'UTC')::text")?,
        "2025-12-31 14:30:00"
    );
    assert_eq!(
        scalar_text(&mut s, "SELECT ('2024-01-01 12:00 SAT'::timestamptz AT TIME ZONE 'UTC')::text")?,
        "2024-01-01 02:30:00"
    );
    assert_eq!(
        scalar_text(&mut s, "SELECT utc_offset::text FROM pg_timezone_abbrevs WHERE abbrev = 'EAST'")?,
        "10:00:00"
    );
    // pg_timezone_abbrevs_abbrevs() returns entries in sorted order (SAT before ZULU).
    assert_eq!(
        scalar_text(
            &mut s,
            "WITH a AS (SELECT row_number() OVER () AS rn, abbrev FROM pg_timezone_abbrevs_abbrevs()) \
             SELECT ((SELECT rn FROM a WHERE abbrev = 'SAT') < (SELECT rn FROM a WHERE abbrev = 'ZULU'))::text"
        )?,
        "true"
    );
    // Invalid set rejected with 22023.
    let bad = s.simple_query("SET timezone_abbreviations = 'Bogus';").err();
    assert!(bad.is_some_and(|e| e.sqlstate.code() == "22023"), "expected 22023 for invalid tz abbrev set");
    s.simple_query("RESET timezone_abbreviations;")?;

    // Session zone abbreviation (America/Montevideo MMT) takes precedence over DEFAULT_ABBREVS (PG 18.7 timestamptz.sql).
    s.simple_query("SET timezone = 'America/Montevideo';")?;
    assert_eq!(
        scalar_text(&mut s, "SELECT ('1912-01-01 00:00 MMT'::timestamptz AT TIME ZONE 'UTC')::text")?,
        "1912-01-01 03:44:51"
    );
    s.simple_query("RESET timezone;")?;

    // 4. Vacuum cutoff GUCs & timing flags smoke.
    s.simple_query("CREATE TABLE w87_v(id int); INSERT INTO w87_v VALUES (1);")?;
    s.simple_query("SET vacuum_failsafe_age = 1600000000; SET vacuum_freeze_table_age = 150000000;")?;
    s.simple_query("VACUUM w87_v;")?;
    s.simple_query("SET track_cost_delay_timing = on; SET track_wal_io_timing = on;")?;
    s.simple_query("RESET track_cost_delay_timing; RESET track_wal_io_timing;")?;

    // 5. track_activity_query_size truncates UTF-8 queries cleanly on first AND cached hits;
    //    log_recovery_conflict_waits accepts non-"on" PG boolean literals ('true').
    let tmp = tempfile::tempdir().map_err(|e| pgarbor_common::PgError::internal(e.to_string()))?;
    let opts = OpenOptions {
        settings: vec![
            ("track_activity_query_size".to_string(), "128".to_string()),
            ("log_recovery_conflict_waits".to_string(), "true".to_string()),
            ("log_startup_progress_interval".to_string(), "5000".to_string()),
        ],
        ..OpenOptions::default()
    };
    let db2 = Database::create(tmp.path().join("w87.pga"), opts)?;
    let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&logs);
    db2.on_server_log(move |msg| {
        if let Ok(mut buf) = sink.lock() {
            buf.push(msg.to_owned());
        }
    });
    db2.log_recovery_conflict_wait("buffer pin", 12.5);
    db2.log_startup_progress("syncing data directory", 6_500.0);
    let captured = logs.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(captured.iter().any(|l| l.contains("recovery still waiting after 12.500 ms: buffer pin")), "{captured:?}");
    assert!(captured.iter().any(|l| l.contains("syncing data directory, elapsed time: 6.50 s")), "{captured:?}");

    let mut s2 = db2.session("main", SessionOptions::default())?;
    let mut observer = db2.session("main", SessionOptions::default())?;
    let long_sql = format!("BEGIN; SELECT '{}'", "é".repeat(120));
    let _ = s2.simple_query(&long_sql)?;
    let _ = s2.simple_query("COMMIT;")?;
    let long_cached = format!("SELECT '{}'", "é".repeat(120));
    let _ = s2.simple_query(&long_cached)?;
    let _ = s2.simple_query(&long_cached)?; // exercise plan-cache hit path!
    let pid = scalar_text(&mut s2, "SELECT pg_backend_pid()::text")?;
    let _ = s2.simple_query(&long_cached)?;
    let len_bytes: usize = scalar_text(
        &mut observer,
        &format!("SELECT octet_length(query)::text FROM pg_stat_activity WHERE pid = {pid}"),
    )?
    .parse()
    .unwrap_or(999);
    assert!(len_bytes <= 128, "expected truncated query <= 128 bytes, got {len_bytes}");
    assert!(len_bytes > 0, "expected non-empty truncated query");
    Ok(())
}

#[path = "session_utility_wave88_tests.rs"]
mod session_utility_wave88_tests;
