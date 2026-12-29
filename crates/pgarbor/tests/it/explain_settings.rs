//! `EXPLAIN (SETTINGS)` and the `Disabled` mark. Expected text is PostgreSQL 18.6's.

use crate::support;

use pgarbor::Session;
use pgarbor_types::Datum;
use support::{execute, rows};

fn lines(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .iter()
        .map(|r| match r.first() {
            Some(Datum::Text(t)) => t.to_string(),
            other => panic!("not a plan line: {other:?}"),
        })
        .collect()
}

#[test]
fn settings_list_changed_planner_parameters_in_the_order_they_were_set() {
    let (_db, mut s) = crate::support::open_main();
    let explain = "EXPLAIN (SETTINGS, COSTS OFF) SELECT 1";
    assert_eq!(lines(&mut s, explain), ["Result"]);
    for sql in [
        "SET enable_sort = off",
        "SET work_mem = '8MB'",
        "SET search_path = public, pg_catalog",
        "SET application_name = 'x y'",
        "SET random_page_cost = 4",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(
        lines(&mut s, explain),
        ["Result", "Settings: enable_sort = 'off', work_mem = '8MB', search_path = 'public, pg_catalog'"]
    );
    execute(&mut s, "RESET enable_sort");
    execute(&mut s, "RESET search_path");
    execute(&mut s, "SET enable_sort = off");
    assert_eq!(lines(&mut s, explain), ["Result", "Settings: work_mem = '8MB', enable_sort = 'off'"]);
}

#[test]
fn nodes_used_against_a_switch_are_marked() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE t (a int4)");
    execute(&mut s, "SET enable_sort = off");
    assert_eq!(
        lines(&mut s, "EXPLAIN (COSTS OFF) SELECT a FROM t ORDER BY a"),
        ["Sort", "  Disabled: true", "  Sort Key: a", "  ->  Seq Scan on t"]
    );
}

fn total_cost(plan_lines: &[String]) -> f64 {
    let first = &plan_lines[0];
    let after = first.split("..").nth(1).unwrap_or_else(|| panic!("no cost range in {first}"));
    let num = after.split(' ').next().unwrap_or_else(|| panic!("bad cost range in {first}"));
    num.parse::<f64>().unwrap_or_else(|e| panic!("bad cost {num}: {e}"))
}

#[test]
fn cost_gucs_change_explain_plan_costs_and_reset_restores_them() {
    let (_db, mut s) = crate::support::open_main();
    execute(
        &mut s,
        "CREATE TABLE cost_t (id int primary key, k int, pad text);
         INSERT INTO cost_t SELECT g, (g * 7919) % 5000, repeat('x', 80) FROM generate_series(1, 5000) g;
         CREATE INDEX cost_t_k_idx ON cost_t (k);
         ANALYZE cost_t;",
    );
    let seq_q = "EXPLAIN (SETTINGS) SELECT * FROM cost_t";
    let base_seq = total_cost(&lines(&mut s, seq_q));
    execute(&mut s, "SET seq_page_cost = 10");
    let hi_seq = total_cost(&lines(&mut s, seq_q));
    assert!(hi_seq > base_seq, "expected seq_page_cost=10 ({hi_seq}) > default ({base_seq})");

    execute(&mut s, "RESET seq_page_cost");
    execute(&mut s, "SET cpu_tuple_cost = 0.5");
    let hi_cpu = total_cost(&lines(&mut s, seq_q));
    assert!(hi_cpu > base_seq, "expected cpu_tuple_cost=0.5 ({hi_cpu}) > default ({base_seq})");

    execute(&mut s, "RESET ALL");
    let idx_q = "EXPLAIN (SETTINGS) SELECT * FROM cost_t WHERE k BETWEEN 100 AND 1200";
    let base_idx = total_cost(&lines(&mut s, idx_q));
    execute(&mut s, "SET random_page_cost = 100");
    let hi_rand = total_cost(&lines(&mut s, idx_q));
    assert!(hi_rand > base_idx, "expected random_page_cost=100 ({hi_rand}) > default ({base_idx})");

    execute(&mut s, "RESET ALL");
    execute(&mut s, "SET enable_seqscan = off; SET enable_bitmapscan = off");
    let base_ecs = total_cost(&lines(&mut s, idx_q));
    execute(&mut s, "SET effective_cache_size = '64kB'");
    let low_ecs = total_cost(&lines(&mut s, idx_q));
    assert!(low_ecs != base_ecs, "expected effective_cache_size='64kB' ({low_ecs}) != default ({base_ecs})");

    execute(&mut s, "RESET ALL");
    assert_eq!(total_cost(&lines(&mut s, seq_q)), base_seq);
    assert_eq!(total_cost(&lines(&mut s, idx_q)), base_idx);
}
