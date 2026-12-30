//! Smoke tests for Wave 83 refactors: `pgarbor-catalog` / `pgarbor-sql` / `pgarbor-plan` /
//! `pgarbor-exec` parameter-struct refactors (`ALTER COLUMN TYPE`, recursive CTE, `MERGE`,
//! `GRANT`/`REVOKE`, partitioned aggregate & hash join) and observability GUCs (`log_statement`,
//! `log_duration`, `log_min_duration_statement`).
use std::sync::{Arc, Mutex};

use super::{scalar_text, Database, Result, SessionOptions};

#[test]
fn wave83_obs_gucs_alter_merge_cte_grant_and_partagg_smoke() -> Result<()> {
    let db = Database::in_memory()?;
    let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&logs);
    db.on_server_log(move |msg| {
        if let Ok(mut buf) = sink.lock() {
            buf.push(msg.to_owned());
        }
    });

    let mut s = db.session("main", SessionOptions::default())?;

    // Default observability settings emit zero log lines.
    s.simple_query("CREATE TABLE w83_items(id int primary key, val text);")?;
    assert!(logs.lock().unwrap_or_else(|e| e.into_inner()).is_empty());

    // ALTER TABLE ... ALTER COLUMN ... TYPE ... USING ... (Lane A AlterColumnTypeSpec).
    s.simple_query("INSERT INTO w83_items VALUES (1, '10'), (2, '20');")?;
    s.simple_query("ALTER TABLE w83_items ALTER COLUMN val TYPE int USING val::int;")?;
    assert_eq!(scalar_text(&mut s, "SELECT sum(val)::text FROM w83_items")?, "30");

    // MERGE INTO (Lane E MergeEnv / MergeConfig).
    s.simple_query("CREATE TABLE w83_src(id int, val int); INSERT INTO w83_src VALUES (2, 25), (3, 30);")?;
    s.simple_query(
        "MERGE INTO w83_items t USING w83_src src ON t.id = src.id \
         WHEN MATCHED THEN UPDATE SET val = src.val \
         WHEN NOT MATCHED THEN INSERT (id, val) VALUES (src.id, src.val);",
    )?;
    assert_eq!(scalar_text(&mut s, "SELECT sum(val)::text FROM w83_items")?, "65");

    // Recursive CTE (Lane B RecursiveUnion / CteItem).
    assert_eq!(
        scalar_text(
            &mut s,
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5) \
             SELECT sum(n)::text FROM r",
        )?,
        "15"
    );

    // GRANT / REVOKE (Lane A AclTarget / ColumnAclTarget).
    s.simple_query("CREATE ROLE w83_reader; GRANT SELECT (id) ON w83_items TO w83_reader; REVOKE SELECT (id) ON w83_items FROM w83_reader;")?;

    // Partitioned table aggregate + hash join (Lanes C/D + partition_agg.rs).
    s.simple_query(
        "CREATE TABLE w83_p(k int, v int) PARTITION BY RANGE (k); \
         CREATE TABLE w83_p1 PARTITION OF w83_p FOR VALUES FROM (0) TO (10); \
         CREATE TABLE w83_p2 PARTITION OF w83_p FOR VALUES FROM (10) TO (20); \
         INSERT INTO w83_p VALUES (1, 10), (2, 20), (11, 30), (12, 40);",
    )?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT count(*)::text FROM (SELECT p.k, sum(p.v) FROM w83_p p JOIN w83_items i ON i.id = p.k GROUP BY p.k) q",
        )?,
        "2"
    );

    // Observability GUCs (Lane F): log_statement, log_duration, log_min_duration_statement.
    s.simple_query("SET log_statement = 'ddl';")?;
    s.simple_query("SELECT 1;")?;
    assert!(logs.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    s.simple_query("CREATE TABLE w83_logged(a int);")?;
    assert!(logs.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|l| l.contains("CREATE TABLE w83_logged")));

    logs.lock().unwrap_or_else(|e| e.into_inner()).clear();
    s.simple_query("SET log_statement = 'mod';")?;
    s.simple_query("SELECT 2;")?;
    s.simple_query("INSERT INTO w83_logged VALUES (7);")?;
    let mod_logs = logs.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(!mod_logs.iter().any(|l| l.contains("SELECT 2")));
    assert!(mod_logs.iter().any(|l| l.contains("INSERT INTO w83_logged")));

    logs.lock().unwrap_or_else(|e| e.into_inner()).clear();
    s.simple_query("SET log_statement = 'none'; SET log_duration = on; SET log_min_duration_statement = 0;")?;
    s.simple_query("SELECT 3;")?;
    let dur_logs = logs.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(dur_logs.iter().any(|l| l.contains("duration:") && l.contains("SELECT 3")));
    Ok(())
}

#[path = "session_utility_wave84_tests.rs"]
mod session_utility_wave84_tests;
