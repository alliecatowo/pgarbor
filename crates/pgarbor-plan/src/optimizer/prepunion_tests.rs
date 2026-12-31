use super::*;
use super::paths::plan_union_children;
use crate::context::{PlanContext, PlanOptions};
use pgarbor_catalog::testing;
use pgarbor_common::SqlState;
use pgarbor_sql::ir::ExprKind;
use pgarbor_types::Datum;

fn tle(expr: BoundExpr, resno: i16, name: &str) -> SetOpTargetEntry {
    SetOpTargetEntry { expr, resno, resname: name.to_string(), ressortgroupref: 0, resjunk: false }
}

fn sgc(sortop: Oid, hashable: bool) -> SortGroupClause {
    SortGroupClause { tle_sort_group_ref: 0, eqop: 96, sortop, nulls_first: false, hashable }
}

fn leaf_subquery(rtindex: u32, name: &str, ty: TypeId, rows: f64, workers: u32) -> SetOpSubquery {
    let entry = tle(BoundExpr::column(0, rtindex, 1, ty), 1, name);
    let cheapest = SetOpPath {
        kind: SetOpPathKind::LeafPlaceholder { rtindex },
        cost: Cost { startup: 0.0, total: rows },
        rows,
        width: 4.0,
        disabled_nodes: 0,
        pathkeys: Vec::new(),
        parallel_safe: workers > 0,
        parallel_workers: 0,
    };
    let partial_paths = if workers > 0 {
        vec![SetOpPath {
            kind: SetOpPathKind::LeafPlaceholder { rtindex },
            cost: Cost { startup: 0.0, total: rows / f64::from(workers) },
            rows: rows / f64::from(workers),
            width: 4.0,
            disabled_nodes: 0,
            pathkeys: Vec::new(),
            parallel_safe: true,
            parallel_workers: workers,
        }]
    } else {
        Vec::new()
    };
    SetOpSubquery {
        processed_tlist: vec![entry.clone()],
        parse_target_list: vec![entry],
        has_grouping_or_distinct: false,
        consider_parallel: workers > 0,
        has_lateral_refs: false,
        limit_tuples: -1.0,
        setop_pathkeys: vec![1],
        paths: vec![cheapest.clone()],
        partial_paths,
        cheapest_total_path: Some(cheapest),
        estimated_groups: Some(rows),
    }
}

fn with_state<T>(f: impl FnOnce(&PlannerState<'_>) -> Result<T>) -> Result<T> {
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
    let st = PlannerState::new(&ctx);
    f(&st)
}

#[test]
fn generate_setop_tlist_hacks_constants_and_relabels_collation() -> Result<()> {
    let input = vec![
        tle(BoundExpr::constant(Datum::Int4(7), TypeId::INT4), 1, "c1"),
        tle(BoundExpr::column(0, 2, 2, TypeId::TEXT).collated(100), 2, "c2"),
    ];
    let refnames = vec![
        tle(BoundExpr::constant(Datum::Int4(0), TypeId::INT4), 1, "left1"),
        tle(BoundExpr::constant(Datum::Int4(0), TypeId::INT4), 2, "left2"),
    ];
    let (out, trivial) = generate_setop_tlist(
        &[TypeId::INT4, TypeId::TEXT],
        &[0, 950],
        5,
        true,
        &input,
        &refnames,
        None,
    )?;
    assert!(!trivial);
    assert!(matches!(out[0].expr.kind, ExprKind::Const(Datum::Int4(7))));
    assert_eq!(out[0].resname, "left1");
    assert_eq!(out[0].ressortgroupref, 1);
    assert_eq!(out[1].expr.collation, 950);
    assert_eq!(out[1].resname, "left2");
    assert_eq!(out[1].ressortgroupref, 2);
    Ok(())
}

#[test]
fn generate_append_tlist_reconciles_typmods() -> Result<()> {
    let t_v10 = TypeId { oid: oids::VARCHAR, typmod: 14 };
    let t_v20 = TypeId { oid: oids::VARCHAR, typmod: 24 };
    let t_base = TypeId { oid: oids::VARCHAR, typmod: -1 };
    let a = vec![tle(BoundExpr::column(0, 1, 1, t_v10), 1, "a")];
    let b = vec![tle(BoundExpr::column(0, 2, 1, t_v20), 1, "b")];
    let out = generate_append_tlist(&[t_base], &[100], &[&a, &b], &a)?;
    assert_eq!(out[0].expr.ty.typmod, -1);
    assert!(matches!(out[0].expr.kind, ExprKind::Column(c) if c.rt_index == 0 && c.attnum == 1));
    let same = generate_append_tlist(&[t_base], &[100], &[&a, &a], &a)?;
    assert_eq!(same[0].expr.ty.typmod, 14);
    Ok(())
}

#[test]
fn plan_union_children_flattens_and_preserves_order() -> Result<()> {
    with_state(|st| {
        let inner = SetOperationStmt {
            op: SetOpKind::Union,
            all: true,
            larg: SetOpTree::Leaf(1),
            rarg: SetOpTree::Leaf(2),
            col_types: vec![TypeId::INT4],
            col_collations: vec![0],
            group_clauses: vec![sgc(97, true)],
        };
        let outer = SetOperationStmt {
            op: SetOpKind::Union,
            all: false,
            larg: SetOpTree::Op(Box::new(inner)),
            rarg: SetOpTree::Leaf(3),
            col_types: vec![TypeId::INT4],
            col_collations: vec![0],
            group_clauses: vec![sgc(97, true)],
        };
        let mut root = SetOpRoot {
            st,
            topop: &outer,
            has_recursion: false,
            wt_param_id: -1,
            tuple_fraction: 0.0,
            has_outer_plan_params: false,
            query_pathkeys: Vec::new(),
            non_recursive_path: None,
            processed_tlist: Vec::new(),
            subqueries: vec![
                None,
                Some(leaf_subquery(1, "a", TypeId::INT4, 10.0, 2)),
                Some(leaf_subquery(2, "b", TypeId::INT4, 20.0, 2)),
                Some(leaf_subquery(3, "c", TypeId::INT4, 30.0, 2)),
            ],
            plan_leaf: None,
            coerce_expr: None,
            estimate_groups: None,
        };
        let children = plan_union_children(&mut root, &outer, &[tle(BoundExpr::column(0, 1, 1, TypeId::INT4), 1, "a")])?;
        let ids: Vec<u32> = children.iter().filter_map(|c| c.rel.relids.single()).collect();
        assert_eq!(ids, vec![1, 2, 3]);
        Ok(())
    })
}

#[test]
fn intersect_swaps_smaller_input_first_while_except_keeps_order() -> Result<()> {
    with_state(|st| {
        let subs = vec![
            None,
            Some(leaf_subquery(1, "big", TypeId::INT4, 100.0, 0)),
            Some(leaf_subquery(2, "small", TypeId::INT4, 5.0, 0)),
        ];
        let intersect = SetOperationStmt {
            op: SetOpKind::Intersect,
            all: false,
            larg: SetOpTree::Leaf(1),
            rarg: SetOpTree::Leaf(2),
            col_types: vec![TypeId::INT4],
            col_collations: vec![0],
            group_clauses: vec![sgc(97, true)],
        };
        let mut root = SetOpRoot {
            st,
            topop: &intersect,
            has_recursion: false,
            wt_param_id: -1,
            tuple_fraction: 0.0,
            has_outer_plan_params: false,
            query_pathkeys: Vec::new(),
            non_recursive_path: None,
            processed_tlist: Vec::new(),
            subqueries: subs.clone(),
            plan_leaf: None,
            coerce_expr: None,
            estimate_groups: None,
        };
        let rel = plan_set_operations(&mut root)?;
        let best = rel.cheapest_total_path.ok_or_else(|| PgError::internal("no path"))?;
        match best.kind {
            SetOpPathKind::SetOp { cmd, lpath, rpath, .. } => {
                assert_eq!(cmd, SetOpCmd::Intersect);
                assert_eq!(lpath.rows, 5.0);
                assert_eq!(rpath.rows, 100.0);
            }
            other => return Err(PgError::internal(format!("unexpected path: {other:?}"))),
        }

        let except = SetOperationStmt { op: SetOpKind::Except, ..intersect };
        let mut root = SetOpRoot {
            st,
            topop: &except,
            has_recursion: false,
            wt_param_id: -1,
            tuple_fraction: 0.0,
            has_outer_plan_params: false,
            query_pathkeys: Vec::new(),
            non_recursive_path: None,
            processed_tlist: Vec::new(),
            subqueries: subs,
            plan_leaf: None,
            coerce_expr: None,
            estimate_groups: None,
        };
        let rel = plan_set_operations(&mut root)?;
        let best = rel.cheapest_total_path.ok_or_else(|| PgError::internal("no path"))?;
        match best.kind {
            SetOpPathKind::SetOp { cmd, lpath, rpath, .. } => {
                assert_eq!(cmd, SetOpCmd::Except);
                assert_eq!(lpath.rows, 100.0);
                assert_eq!(rpath.rows, 5.0);
            }
            other => return Err(PgError::internal(format!("unexpected path: {other:?}"))),
        }
        Ok(())
    })
}

#[test]
fn parallel_append_workers_matches_pg_leftmost_one_pos() {
    let mk = |w| SetOpPath {
        kind: SetOpPathKind::LeafPlaceholder { rtindex: 1 },
        cost: Cost::default(),
        rows: 10.0,
        width: 4.0,
        disabled_nodes: 0,
        pathkeys: Vec::new(),
        parallel_safe: true,
        parallel_workers: w,
    };
    assert_eq!(parallel_append_workers(&[mk(1), mk(1), mk(1), mk(1)], true, 8), 3);
    assert_eq!(parallel_append_workers(&[mk(2), mk(2), mk(2), mk(2), mk(2), mk(2), mk(2), mk(2)], true, 2), 2);
    assert_eq!(parallel_append_workers(&[mk(1), mk(1), mk(1), mk(1)], false, 8), 1);
}

#[test]
fn recursive_union_requires_hashable_for_distinct() -> Result<()> {
    with_state(|st| {
        let op = SetOperationStmt {
            op: SetOpKind::Union,
            all: false,
            larg: SetOpTree::Leaf(1),
            rarg: SetOpTree::Leaf(2),
            col_types: vec![TypeId::INT4],
            col_collations: vec![0],
            group_clauses: vec![sgc(0, false)],
        };
        let mut root = SetOpRoot {
            st,
            topop: &op,
            has_recursion: true,
            wt_param_id: 0,
            tuple_fraction: 0.0,
            has_outer_plan_params: false,
            query_pathkeys: Vec::new(),
            non_recursive_path: None,
            processed_tlist: Vec::new(),
            subqueries: vec![
                None,
                Some(leaf_subquery(1, "a", TypeId::INT4, 1.0, 0)),
                Some(leaf_subquery(2, "b", TypeId::INT4, 1.0, 0)),
            ],
            plan_leaf: None,
            coerce_expr: None,
            estimate_groups: None,
        };
        let err = plan_set_operations(&mut root).err().ok_or_else(|| PgError::internal("expected error"))?;
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        Ok(())
    })
}
