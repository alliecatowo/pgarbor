use super::*;
use std::sync::Arc;

use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
use pgarbor_catalog::model::relation::{Persistence, RelKind};
use pgarbor_catalog::model::stats::{ColumnStats, RelationStats, StatSlot};
use pgarbor_catalog::model::CatalogObject;
use pgarbor_catalog::persist;
use pgarbor_catalog::snapshot::CatalogSnapshot;
use pgarbor_catalog::testing;
use pgarbor_sql::ir::{BoolExpr, OpExpr, OpRef};
use pgarbor_types::catalog_data::Volatility;

use crate::context::{PlanContext, PlanOptions};
use crate::plan::{CteDef, Estimate, ProjectNode, SeqScan};

fn table_with_stats(
    kv: &mut pgarbor_common::MemKv,
    env: &pgarbor_catalog::CatalogEnv,
    name: &str,
    cols: &[(&str, TypeId)],
    make_stats: impl FnOnce(pgarbor_common::Oid) -> RelationStats,
) -> Result<(pgarbor_common::Oid, pgarbor_catalog::CatalogEnv)> {
    let mut oid = 0;
    let spec = CreateTableSpec {
        namespace: 2200,
        name: name.to_string(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: cols.iter().map(|(c, ty)| ColumnSpec::new(*c, *ty)).collect(),
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let (_, _) = testing::run(kv, env, |t| {
        if let Some(created) = t.create_table(&spec)? {
            oid = created.table;
        }
        Ok(())
    })?;
    let stats = make_stats(oid);
    persist::put_object_version(kv, &CatalogObject::Stats(Arc::new(stats)), None)?;
    let next = env.with_snapshot(CatalogSnapshot::load(kv)?);
    Ok((oid, next))
}

fn scan_plan(rt: u32, oid: u32, name: &str, ncols: usize, quals: Vec<BoundExpr>) -> LogicalPlan {
    let table = TableRef {
        oid,
        schema: "public".to_string(),
        name: name.to_string(),
        alias: name.to_string(),
        ncols: ncols as u32,
        col_types: vec![TypeId::INT4; ncols],
        check_as: None,
        select_cols: Vec::new(),
        select_acl: None,
    };
    LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: rt,
            source: ScanSource::Table { table, is_virtual: false },
            quals,
            with_rowid: false,
            system: Vec::new(),
            policies: Vec::new(),
            reads: None,
        })),
        vars: (1..=ncols as i16).map(|a| BoundExpr::column(0, rt, a, TypeId::INT4)).collect(),
        out: Vec::new(),
        rels: vec![rt],
        level: 0,
    }
}

fn op_expr(name: &str, l: BoundExpr, r: BoundExpr) -> BoundExpr {
    let op = OpRef { op: 0, proc: 0, name: name.to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 };
    BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args: vec![l, r] })), TypeId::BOOL)
}

#[test]
fn or_join_qual_uses_side_histograms() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (oid1, env) = table_with_stats(&mut kv, &env, "a", &[("x", TypeId::INT4)], |relation| RelationStats {
        relation,
        pages: 1,
        tuples: 150.0,
        columns: vec![ColumnStats {
            attnum: 1,
            inherited: false,
            null_frac: 0.0,
            width: 4,
            distinct: 15.0,
            slots: vec![StatSlot {
                kind: KIND_HISTOGRAM,
                op: 0,
                collation: 0,
                numbers: Vec::new(),
                value_type: 0,
                values: (0..=15).map(|i| Datum::Int4(i * 2)).collect(),
            }],
        }],
        ..RelationStats::default()
    })?;
    let (oid2, env) = table_with_stats(&mut kv, &env, "b", &[("y", TypeId::INT4)], |relation| RelationStats {
        relation,
        pages: 1,
        tuples: 100.0,
        columns: vec![ColumnStats {
            attnum: 1,
            inherited: false,
            null_frac: 0.0,
            width: 4,
            distinct: 10.0,
            slots: vec![StatSlot {
                kind: KIND_HISTOGRAM,
                op: 0,
                collation: 0,
                numbers: Vec::new(),
                value_type: 0,
                values: (0..=10).map(|i| Datum::Int4(i * 3)).collect(),
            }],
        }],
        ..RelationStats::default()
    })?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let st = PlannerState::new(&ctx);
    let left = scan_plan(1, oid1, "a", 1, Vec::new());
    let right = scan_plan(2, oid2, "b", 1, Vec::new());
    let qual = BoundExpr::new(
        ExprKind::Bool(Box::new(BoolExpr {
            op: BoolOp::Or,
            args: vec![
                op_expr(">", BoundExpr::column(0, 1, 1, TypeId::INT4), BoundExpr::constant(Datum::Int4(5), TypeId::INT4)),
                op_expr("<", BoundExpr::column(0, 2, 1, TypeId::INT4), BoundExpr::constant(Datum::Int4(20), TypeId::INT4)),
            ],
        })),
        TypeId::BOOL,
    );
    let sel = selectivity(&st, &[qual], (&left, &right), (100.0, 60.0), false)?;
    assert!(sel > 0.90 && sel < 0.97, "expected ~0.94 from histograms, got {sel}");
    Ok(())
}

#[test]
fn unanalyzed_small_table_keeps_five_groups_with_self_equality() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (oid, env) = table_with_stats(
        &mut kv,
        &env,
        "int8_tbl",
        &[("q1", TypeId::INT8), ("q2", TypeId::INT8)],
        |relation| RelationStats { relation, pages: 1, tuples: 5.0, ..RelationStats::default() },
    )?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let st = PlannerState::new(&ctx);
    let q2 = BoundExpr::column(0, 1, 2, TypeId::INT8);
    let scan = scan_plan(1, oid, "int8_tbl", 2, vec![op_expr("=", q2.clone(), q2.clone())]);
    let (n, _) = groups(&st, &scan, &[BoundExpr::column(0, 1, 1, TypeId::INT8), q2], 5.0)?;
    assert_eq!(n, 5.0);
    Ok(())
}

#[test]
fn materialized_cte_scan_inherits_column_distinct_estimate() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (oid, env) = table_with_stats(&mut kv, &env, "tenk1", &[("unique1", TypeId::INT4)], |relation| RelationStats {
        relation,
        pages: 50,
        tuples: 10000.0,
        columns: vec![ColumnStats { attnum: 1, inherited: false, null_frac: 0.0, width: 4, distinct: -1.0, slots: Vec::new() }],
        ..RelationStats::default()
    })?;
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
    let mut scan_node = PlanNode::new(
        NodeKind::SeqScan(SeqScan {
            table: TableRef {
                oid,
                schema: "public".to_string(),
                name: "tenk1".to_string(),
                alias: "b".to_string(),
                ncols: 1,
                col_types: vec![TypeId::INT4],
                check_as: None,
                select_cols: Vec::new(),
                select_acl: None,
            },
            filter: None,
            with_rowid: false,
            system: Vec::new(),
            needed: vec![true],
            sample: None,
            tid: None,
        }),
        vec![crate::plan::OutCol { name: "unique1".to_string(), ty: TypeId::INT4 }],
    );
    scan_node.vars = vec![BoundExpr::column(0, 1, 1, TypeId::INT4)];
    scan_node.est = Estimate { rows: 10000.0, width: 4, ..Estimate::default() };
    let mut proj = PlanNode::new(
        NodeKind::Project(Box::new(ProjectNode::new(scan_node, vec![BoundExpr::column(0, 1, 1, TypeId::INT4)]))),
        vec![crate::plan::OutCol { name: "unique1".to_string(), ty: TypeId::INT4 }],
    );
    proj.vars = vec![BoundExpr::column(0, 1, 1, TypeId::INT4)];
    proj.est = Estimate { rows: 10000.0, width: 4, ..Estimate::default() };
    st.ctes.push(CteDef {
        id: 0,
        name: "x".to_string(),
        body: CteBodyPlan::Query(proj),
        columns: vec![crate::plan::OutCol { name: "unique1".to_string(), ty: TypeId::INT4 }],
        materialize: true,
    });
    let cte_scan = LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: 1,
            source: ScanSource::Cte { cte_id: 0 },
            quals: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            policies: Vec::new(),
            reads: None,
        })),
        vars: vec![BoundExpr::column(0, 1, 1, TypeId::INT4)],
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    };
    let (n, guess) = groups(&st, &cte_scan, &[BoundExpr::column(0, 1, 1, TypeId::INT4)], 10000.0)?;
    assert_eq!(n, 10000.0);
    assert!(!guess);
    Ok(())
}

#[test]
fn semi_join_equal_clamps_by_inner_join_bound() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (oid_l, env) = table_with_stats(&mut kv, &env, "p2_p3", &[("b", TypeId::INT4)], |relation| RelationStats {
        relation,
        pages: 1,
        tuples: 33.0,
        columns: vec![ColumnStats { attnum: 1, inherited: false, null_frac: 0.0, width: 4, distinct: -1.0, slots: Vec::new() }],
        ..RelationStats::default()
    })?;
    let (oid_r, env) = table_with_stats(&mut kv, &env, "p1e_p3", &[("x", TypeId::INT4)], |relation| RelationStats {
        relation,
        pages: 1,
        tuples: 50.0,
        columns: vec![ColumnStats { attnum: 1, inherited: false, null_frac: 0.0, width: 4, distinct: -1.0, slots: Vec::new() }],
        ..RelationStats::default()
    })?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let st = PlannerState::new(&ctx);
    let left = scan_plan(1, oid_l, "p2_p3", 1, Vec::new());
    let right = scan_plan(2, oid_r, "p1e_p3", 1, Vec::new());
    let lv = values(&st, &left, &BoundExpr::column(0, 1, 1, TypeId::INT4), 33.0)?;
    let rv = values(&st, &right, &BoundExpr::column(0, 2, 1, TypeId::INT4), 2.0)?;
    // PG 18.7 `selfuncs.c:2421`: `min(2/33, 2 * 1/50) = 0.04`, giving `33 * 0.04 = 1.32` -> `rows=1`.
    let sel = equal(&lv, &rv, Some(2.0), None);
    assert!((sel - 0.04).abs() < 1e-9, "expected 0.04, got {sel}");
    assert_eq!(clamp_rows(33.0 * sel), 1.0);
    Ok(())
}

#[test]
fn output_of_stops_at_multi_col_group_or_distinct_and_marks_single_distinct_unique() -> Result<()> {
    use crate::logical::{LogicalAggregate, LogicalDistinct, LogicalProject};

    let id = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let c_id = BoundExpr::column(0, 1, 2, TypeId::INT4);
    let scan = scan_plan(1, 16384, "b", 2, Vec::new());

    // `GROUP BY b.id, b.c_id` (join:7355): stops at Aggregate instead of exposing base PK stats.
    let agg = LogicalPlan {
        node: LogicalNode::Aggregate(Box::new(LogicalAggregate {
            input: scan.clone(),
            group_exprs: vec![id.clone(), c_id.clone()],
            grouping_sets: None,
            aggrefs: Vec::new(),
            having: Vec::new(),
        })),
        vars: vec![id.clone(), c_id.clone()],
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    };
    let proj_agg = LogicalPlan {
        node: LogicalNode::Project(Box::new(LogicalProject {
            input: agg,
            exprs: vec![id.clone(), c_id.clone()],
            n_visible: 2,
            has_srf: false,
        })),
        vars: vec![id.clone(), c_id.clone()],
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    };
    assert!(output_of(&proj_agg, 0).is_none());

    // `DISTINCT b.id, b.c_id` (join:7370): stops at Distinct instead of exposing base PK stats.
    let distinct_multi = LogicalPlan {
        node: LogicalNode::Distinct(Box::new(LogicalDistinct {
            input: scan.clone(),
            key_slots: vec![0, 1],
            on: false,
        })),
        vars: vec![id.clone(), c_id.clone()],
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    };
    assert!(output_of(&distinct_multi, 0).is_none());

    // `DISTINCT ON (id)` directly over a Scan (join:7391): unique even without a Project below Distinct.
    let distinct_one = LogicalPlan {
        node: LogicalNode::Distinct(Box::new(LogicalDistinct {
            input: scan,
            key_slots: vec![0],
            on: true,
        })),
        vars: vec![id.clone(), c_id],
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    };
    assert!(matches!(output_of(&distinct_one, 0), Some(SubqueryOutput::Unique)));
    assert!(output_of(&distinct_one, 1).is_none());
    Ok(())
}
