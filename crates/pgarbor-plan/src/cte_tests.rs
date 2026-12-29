use super::*;
use crate::context::{PlanContext, PlanOptions};
use pgarbor_catalog::testing;
use pgarbor_sql::ir::{BoundSelect, OutputColumn};

fn empty_query() -> BoundQuery {
    BoundQuery {
        ctes: Vec::new(),
        body: QueryBody::Select(Box::new(BoundSelect::empty())),
        output: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        limit_all: false,
        locking: Vec::new(),
    }
}

fn query_cte(ref_count: u32, materialized: Option<bool>) -> BoundCte {
    BoundCte {
        search_cycle: None,
        aliases: 0,
        requires: Vec::new(),
        name: "c".to_string(),
        columns: Vec::<OutputColumn>::new(),
        body: CteBody::Query(std::sync::Arc::new(empty_query())),
        recursive: false,
        materialized,
        ref_count,
    }
}

#[test]
fn single_reference_is_inlined() {
    assert_eq!(decide(&query_cte(1, None)), Decision::Inline);
}

#[test]
fn two_references_are_materialized() {
    assert_eq!(decide(&query_cte(2, None)), Decision::Materialize);
}

#[test]
fn unreferenced_select_is_dropped() {
    assert_eq!(decide(&query_cte(0, None)), Decision::Skip);
    assert_eq!(decide(&query_cte(0, Some(true))), Decision::Skip);
}

#[test]
fn materialized_hint_forces_cte_def() {
    assert_eq!(decide(&query_cte(1, Some(true))), Decision::Materialize);
}

#[test]
fn not_materialized_inlines_every_reference() {
    assert_eq!(decide(&query_cte(2, Some(false))), Decision::Inline);
    assert_eq!(decide(&query_cte(5, Some(false))), Decision::Inline);
}

#[test]
fn recursive_cte_is_materialized() {
    let mut c = query_cte(2, None);
    c.recursive = true;
    assert_eq!(decide(&c), Decision::Materialize);
}

#[test]
fn plain_query_has_no_dml_volatility_or_selfref() {
    let q = empty_query();
    assert!(!contain_dml(&q));
    assert!(!contain_volatile(&q));
    assert!(!outer_selfref(&q, 1));
}

#[test]
fn locking_clause_counts_as_dml() {
    let mut q = empty_query();
    q.locking.push(pgarbor_sql::ir::LockingClause {
        strength: pgarbor_sql::ir::LockStrength::Update,
        wait: pgarbor_sql::ir::LockWait::Block,
        of: Vec::new(),
    });
    assert!(contain_dml(&q));
    assert_eq!(decide(&BoundCte { body: CteBody::Query(std::sync::Arc::new(q)), ..query_cte(1, None) }), Decision::Materialize);
}

#[test]
fn rank_handles_more_than_thirty_two_scopes() {
    // CTE scope snapshots replaced the old fixed 32-key scratch map.
    let decisions = vec![Decision::Materialize; 64];
    assert_eq!(rank_before(&decisions, 64).expect("rank"), 64);
}

#[test]
fn rank_counts_only_materialized_predecessors() {
    let decs = vec![Decision::Inline, Decision::Materialize, Decision::Skip, Decision::Materialize];
    assert_eq!(rank_before(&decs, 0).ok(), Some(0));
    assert_eq!(rank_before(&decs, 1).ok(), Some(0));
    assert_eq!(rank_before(&decs, 3).ok(), Some(1));
}

/// Needs PLN-13 (`planner::plan_query_node`) for the materialized body.
#[test]
fn two_references_register_one_cte_def() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    register_ctes(&mut st, &[query_cte(2, None)])?;
    assert_eq!(st.ctes.len(), 1);
    assert_eq!(st.ctes[0].id, 0);
    assert!(matches!(st.ctes[0].body, CteBodyPlan::Query(_)));
    unregister_ctes(&mut st);
    assert!(st.cte_scopes.is_empty());
    Ok(())
}

/// Needs PLN-01 (`build::build_query`) for the inlined body.
#[test]
fn single_reference_is_inlined_without_cte_def() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    register_ctes(&mut st, &[query_cte(1, None)])?;
    assert!(st.ctes.is_empty());
    let (source, columns) = plan_cte_reference(&mut st, &RangeKind::Cte { cte_index: 0, levels_up: 0, recursive_self: false, collations: Vec::new(), frame: 0 })?;
    assert!(matches!(source, ScanSource::Subquery(_)));
    assert!(columns.is_empty());
    unregister_ctes(&mut st);
    Ok(())
}
