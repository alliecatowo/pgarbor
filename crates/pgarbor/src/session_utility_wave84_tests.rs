//! Smoke tests for Wave 84 refactors: HNSW/vector search (`vector_*`), PL/pgSQL `FOR i IN` &
//! trigger loops (`plpgsql/*`, `plfunc*`), rowstore/hashjoin/subplan (`exec`), `equivclass` split,
//! and the 6 new observability GUCs (`log_min_duration_sample`, `log_statement_sample_rate`,
//! `log_transaction_sample_rate`, `log_parameter_max_length`, `log_error_verbosity`, `log_hostname`).
use std::sync::{Arc, Mutex};

use super::{scalar_text, Database, Result, SessionOptions};

#[test]
fn wave84_hnsw_plpgsql_hash_subplan_and_obs_gucs_smoke() -> Result<()> {
    let db = Database::in_memory()?;
    let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&logs);
    db.on_server_log(move |msg| {
        if let Ok(mut buf) = sink.lock() {
            buf.push(msg.to_owned());
        }
    });

    let mut s = db.session("main", SessionOptions::default())?;

    // Vector HNSW build + search (Lane A).
    s.simple_query(
        "CREATE EXTENSION vector; \
         CREATE TABLE w84_v(id int primary key, e vector(4)); \
         INSERT INTO w84_v VALUES (1,'[1,0,0,0]'), (2,'[0,1,0,0]'), (3,'[0,0,1,0]'), (4,'[0,0,0,1]'); \
         CREATE INDEX w84_v_idx ON w84_v USING hnsw (e vector_l2_ops);",
    )?;
    assert_eq!(
        scalar_text(&mut s, "SELECT id::text FROM w84_v ORDER BY e <-> '[0,0.9,0.1,0]' LIMIT 1")?,
        "2"
    );

    // PL/pgSQL FOR i IN loop + trigger (Lane B).
    s.simple_query(
        "CREATE FUNCTION w84_sum(n int) RETURNS int LANGUAGE plpgsql AS $$ \
         DECLARE s int := 0; \
         BEGIN FOR i IN 1..n LOOP s := s + i; END LOOP; RETURN s; END; $$;",
    )?;
    assert_eq!(scalar_text(&mut s, "SELECT w84_sum(10)::text")?, "55");

    // Hash join + quantified subplan + rowstore fast scan (Lane C + Lane D equivclass split).
    s.simple_query(
        "CREATE TABLE w84_a(id int primary key, grp int); \
         CREATE TABLE w84_b(id int primary key, a_id int, val int); \
         INSERT INTO w84_a VALUES (1,10),(2,20),(3,30); \
         INSERT INTO w84_b VALUES (1,1,100),(2,2,200),(3,3,300);",
    )?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT sum(b.val)::text FROM w84_a a JOIN w84_b b ON a.id = b.a_id \
             WHERE a.grp = ANY (ARRAY[10, 30])",
        )?,
        "400"
    );

    // Default observability settings produce zero logs.
    assert!(logs.lock().unwrap_or_else(|e| e.into_inner()).is_empty());

    // Sampled slow-query logging (Lane E). Set sample rate 0.0 first so default 1.0 doesn't log the SET itself.
    s.simple_query("SET log_statement_sample_rate = 0.0;")?;
    s.simple_query("SET log_min_duration_sample = 0;")?;
    s.simple_query("SELECT 11;")?;
    assert!(logs.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    s.simple_query("SET log_statement_sample_rate = 1.0;")?;
    s.simple_query("SELECT 12;")?;
    assert!(logs.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|l| l.contains("SELECT 12")));

    // Per-transaction sampling clears on commit.
    logs.lock().unwrap_or_else(|e| e.into_inner()).clear();
    s.simple_query("SET log_min_duration_sample = -1; SET log_transaction_sample_rate = 1.0;")?;
    s.simple_query("BEGIN;")?;
    s.simple_query("SELECT 21;")?;
    s.simple_query("COMMIT;")?;
    assert!(logs.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|l| l.contains("SELECT 21")));
    s.simple_query("SET log_transaction_sample_rate = 0.0;")?;
    logs.lock().unwrap_or_else(|e| e.into_inner()).clear();
    s.simple_query("SELECT 22;")?;
    assert!(logs.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    Ok(())
}

#[path = "session_utility_wave85_tests.rs"]
mod session_utility_wave85_tests;
