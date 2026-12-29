use std::sync::Arc;

use pgarbor_catalog::model::RelKind;
use pgarbor_catalog::testing;
use pgarbor_common::Oid;
use pgarbor_sql::ir::{
    AccessNeeded, AssignTarget, BoundMergeWhen, BoundQuery, BoundSelect, ColumnMark, FromItem, OpExpr, OpRef,
    OutputColumn, QueryBody, RangeColumn, RangeEntry, RangeKind, SubLink, SubLinkKind, TargetColumn, TargetEntry,
    TargetTable,
};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::Datum;

use super::*;
use crate::context::{PlanContext, PlanOptions};

const INT4: Oid = 23;
const INT4_EQ: Oid = 96;
const INT4_LT: Oid = 97;

fn scalar_sublink(val: i32) -> BoundExpr {
    let mut sel = BoundSelect::empty();
    sel.target_list.push(TargetEntry {
        expr: BoundExpr::new(ExprKind::Const(Datum::Int4(val)), TypeId::INT4),
        name: "x".to_string(),
        junk: false,
        origin: None,
    });
    let query = BoundQuery {
        ctes: Vec::new(),
        body: QueryBody::Select(Box::new(sel)),
        output: vec![OutputColumn { name: "x".to_string(), ty: TypeId::INT4, origin: None }],
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        limit_all: false,
        locking: Vec::new(),
    };
    BoundExpr::new(
        ExprKind::SubLink(Box::new(SubLink {
            kind: SubLinkKind::Scalar,
            test: None,
            ops: Vec::new(),
            eq_ops: Vec::new(),
            subquery: Arc::new(query),
        })),
        TypeId::INT4,
    )
}

fn binop(name: &str, oid: Oid, l: BoundExpr, r: BoundExpr) -> BoundExpr {
    let op = OpRef {
        op: oid,
        proc: 0,
        name: name.to_string(),
        volatility: Volatility::Immutable,
        strict: true,
        collation: 0,
    };
    BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args: vec![l, r] })), TypeId::BOOL)
}

fn rel_entry(oid: Oid, name: &str, alias: &str) -> RangeEntry {
    RangeEntry {
        kind: RangeKind::Relation {
            oid,
            schema: "public".to_string(),
            name: name.to_string(),
            rel_kind: RelKind::Table,
            only: false,
            pseudo: None,
            sample: None,
        },
        alias: alias.to_string(),
        written_alias: true,
        columns: vec![RangeColumn {
            name: "a".to_string(),
            ty: TypeId::INT4,
            dropped: false,
            mark: ColumnMark::Plain,
        }],
        lateral: false,
        visible: true,
        access: AccessNeeded {
            select: true,
            insert: false,
            update: false,
            delete: false,
            select_cols: vec![1],
            insert_cols: Vec::new(),
            update_cols: Vec::new(),
            check_as: None,
            view: None,
            rls_wrapper: false,
            lock: false,
        },
    }
}

#[test]
fn merge_on_sublink_planned_once_and_action_before_condition() -> Result<()> {
    let (env, oids) = testing::with_tables(&[("tgt", &[("a", INT4)]), ("src", &[("a", INT4)])])?;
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
    let t_a = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let s_a = BoundExpr::column(0, 2, 1, TypeId::INT4);
    let merge = BoundMerge {
        target: TargetTable {
            oid: oids[0],
            namespace: 2200,
            schema: "public".to_string(),
            name: "tgt".to_string(),
            kind: RelKind::Table,
            columns: vec![TargetColumn {
                attnum: 1,
                name: "a".to_string(),
                ty: TypeId::INT4,
                dropped: false,
                not_null: false,
                collation: 0,
                default: None,
                identity: None,
                generated: None,
            }],
            checks: Vec::new(),
            wco: Vec::new(),
            check_as: None,
            requires: Vec::new(),
        },
        target_rt: 1,
        range_table: vec![rel_entry(oids[0], "tgt", "t"), rel_entry(oids[1], "src", "s")],
        ctes: Vec::new(),
        source: FromItem::Range(2),
        join_condition: BoundExpr::new(
            ExprKind::Bool(Box::new(BoolExpr {
                op: BoolOp::And,
                args: vec![
                    binop("=", INT4_EQ, t_a.clone(), s_a),
                    binop("<", INT4_LT, t_a.clone(), scalar_sublink(10)),
                ],
            })),
            TypeId::BOOL,
        ),
        target_quals: Vec::new(),
        whens: vec![BoundMergeWhen {
            match_kind: MergeMatchKind::Matched,
            condition: Some(binop("<", INT4_LT, t_a, scalar_sublink(30))),
            action: MergeActionKind::Update {
                assignments: vec![Assignment {
                    targets: vec![AssignTarget { attnum: 1, name: "a".to_string(), ty: TypeId::INT4 }],
                    value: scalar_sublink(20),
                }],
            },
        }],
        returning: Vec::new(),
        action_rt: 3,
        old_rt: 4,
        new_rt: 5,
    };
    let node = plan_merge(&mut st, &merge)?;
    // Exactly 3 sub-plans: ON (0), UPDATE action (1), WHEN condition (2) — no duplicate ON sub-plan.
    assert_eq!(st.subplans.len(), 3, "expected 3 subplans, got {}", st.subplans.len());
    let NodeKind::ModifyTable(mt) = node.kind else {
        return Err(PgError::internal("expected ModifyTable"));
    };
    let spec = mt.merge.ok_or_else(|| PgError::internal("expected MergeSpec"))?;
    let mut on_ids = Vec::new();
    if let Some(on) = &spec.on_condition {
        on.walk(&mut |e| {
            if let ExprKind::SubPlan(sp) = &e.kind {
                on_ids.push(sp.plan_id);
            }
            true
        });
    }
    assert_eq!(on_ids, vec![0]);
    let mut act_ids = Vec::new();
    if let MergePlanActionKind::Update(u) = &spec.actions[0].kind {
        u.assignments[0].1.walk(&mut |e| {
            if let ExprKind::SubPlan(sp) = &e.kind {
                act_ids.push(sp.plan_id);
            }
            true
        });
    }
    let mut cond_ids = Vec::new();
    if let Some(c) = &spec.actions[0].condition {
        c.walk(&mut |e| {
            if let ExprKind::SubPlan(sp) = &e.kind {
                cond_ids.push(sp.plan_id);
            }
            true
        });
    }
    assert_eq!(act_ids, vec![1]);
    assert_eq!(cond_ids, vec![2]);
    Ok(())
}

#[test]
fn merge_source_inner_join_drops_one_row() -> Result<()> {
    let (env, oids) = testing::with_tables(&[("tgt", &[("a", INT4)]), ("src", &[("a", INT4)])])?;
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
    let mut q_sel = BoundSelect::empty();
    q_sel.target_list.push(TargetEntry {
        expr: BoundExpr::new(ExprKind::Const(Datum::Int4(2)), TypeId::INT4),
        name: "pid".to_string(),
        junk: false,
        origin: None,
    });
    let q_query = BoundQuery {
        ctes: Vec::new(),
        body: QueryBody::Select(Box::new(q_sel)),
        output: vec![OutputColumn { name: "pid".to_string(), ty: TypeId::INT4, origin: None }],
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        limit_all: false,
        locking: Vec::new(),
    };
    let q_entry = RangeEntry {
        kind: RangeKind::Subquery { query: Box::new(q_query) },
        alias: "q".to_string(),
        written_alias: true,
        columns: vec![RangeColumn {
            name: "pid".to_string(),
            ty: TypeId::INT4,
            dropped: false,
            mark: ColumnMark::Plain,
        }],
        lateral: false,
        visible: true,
        access: AccessNeeded::default(),
    };
    let t_a = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let q_pid = BoundExpr::column(0, 2, 1, TypeId::INT4);
    let s_a = BoundExpr::column(0, 3, 1, TypeId::INT4);
    let merge = BoundMerge {
        target: TargetTable {
            oid: oids[0],
            namespace: 2200,
            schema: "public".to_string(),
            name: "tgt".to_string(),
            kind: RelKind::Table,
            columns: vec![TargetColumn {
                attnum: 1,
                name: "a".to_string(),
                ty: TypeId::INT4,
                dropped: false,
                not_null: false,
                collation: 0,
                default: None,
                identity: None,
                generated: None,
            }],
            checks: Vec::new(),
            wco: Vec::new(),
            check_as: None,
            requires: Vec::new(),
        },
        target_rt: 1,
        range_table: vec![rel_entry(oids[0], "tgt", "pt"), q_entry, rel_entry(oids[1], "src", "pt2")],
        ctes: Vec::new(),
        source: FromItem::Join(Box::new(pgarbor_sql::ir::JoinItem {
            kind: pgarbor_sql::ir::JoinKind::Inner,
            left: FromItem::Range(2),
            right: FromItem::Range(3),
            quals: Some(binop("=", INT4_EQ, q_pid, s_a)),
            using: Vec::new(),
            using_alias: None,
            alias: None,
        })),
        join_condition: binop("=", INT4_EQ, t_a, BoundExpr::new(ExprKind::Const(Datum::Int4(3)), TypeId::INT4)),
        target_quals: Vec::new(),
        whens: vec![BoundMergeWhen {
            match_kind: MergeMatchKind::NotMatchedByTarget,
            condition: None,
            action: MergeActionKind::Insert {
                columns: vec![1],
                values: vec![BoundExpr::new(ExprKind::Const(Datum::Int4(1)), TypeId::INT4)],
                overriding: None,
            },
        }],
        returning: Vec::new(),
        action_rt: 4,
        old_rt: 5,
        new_rt: 6,
    };
    let node = plan_merge(&mut st, &merge)?;
    fn has_result(n: &PlanNode) -> bool {
        matches!(n.kind, NodeKind::Result(_)) || n.children().into_iter().any(has_result)
    }
    assert!(!has_result(&node), "expected OneRow Result node to be dropped from MERGE source: {node:?}");
    Ok(())
}

#[test]
fn inner_merge_flattens_join_source_without_synthetic_marker() -> Result<()> {
    let (env, oids) = testing::with_tables(&[
        ("cj_target", &[("tid", INT4)]),
        ("cj_source1", &[("sid1", INT4), ("scat", INT4)]),
        ("cj_source2", &[("sid2", INT4)]),
    ])?;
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
    let mk_entry = |oid: Oid, name: &str, alias: &str, cols: &[&str]| RangeEntry {
        kind: RangeKind::Relation {
            oid,
            schema: "public".to_string(),
            name: name.to_string(),
            rel_kind: RelKind::Table,
            only: false,
            pseudo: None,
            sample: None,
        },
        alias: alias.to_string(),
        written_alias: true,
        columns: cols
            .iter()
            .map(|c| RangeColumn { name: (*c).to_string(), ty: TypeId::INT4, dropped: false, mark: ColumnMark::Plain })
            .collect(),
        lateral: false,
        visible: true,
        access: AccessNeeded {
            select: true,
            insert: false,
            update: false,
            delete: false,
            select_cols: (1..=cols.len() as i16).collect(),
            insert_cols: Vec::new(),
            update_cols: Vec::new(),
            check_as: None,
            view: None,
            rls_wrapper: false,
            lock: false,
        },
    };
    let t_tid = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let s2_sid2 = BoundExpr::column(0, 2, 1, TypeId::INT4);
    let s1_sid1 = BoundExpr::column(0, 3, 1, TypeId::INT4);
    let s1_scat = BoundExpr::column(0, 3, 2, TypeId::INT4);
    let merge = BoundMerge {
        target: TargetTable {
            oid: oids[0],
            namespace: 2200,
            schema: "public".to_string(),
            name: "cj_target".to_string(),
            kind: RelKind::Table,
            columns: vec![TargetColumn {
                attnum: 1,
                name: "tid".to_string(),
                ty: TypeId::INT4,
                dropped: false,
                not_null: false,
                collation: 0,
                default: None,
                identity: None,
                generated: None,
            }],
            checks: Vec::new(),
            wco: Vec::new(),
            check_as: None,
            requires: Vec::new(),
        },
        target_rt: 1,
        range_table: vec![
            mk_entry(oids[0], "cj_target", "t", &["tid"]),
            mk_entry(oids[2], "cj_source2", "s2", &["sid2"]),
            mk_entry(oids[1], "cj_source1", "s1", &["sid1", "scat"]),
        ],
        ctes: Vec::new(),
        source: FromItem::Join(Box::new(pgarbor_sql::ir::JoinItem {
            kind: pgarbor_sql::ir::JoinKind::Inner,
            left: FromItem::Range(2),
            right: FromItem::Range(3),
            quals: Some(BoundExpr::new(
                ExprKind::Bool(Box::new(BoolExpr {
                    op: BoolOp::And,
                    args: vec![
                        binop("=", INT4_EQ, s1_sid1.clone(), s2_sid2),
                        binop("=", INT4_EQ, s1_scat, BoundExpr::new(ExprKind::Const(Datum::Int4(20)), TypeId::INT4)),
                    ],
                })),
                TypeId::BOOL,
            )),
            using: Vec::new(),
            using_alias: None,
            alias: None,
        })),
        join_condition: binop("=", INT4_EQ, t_tid, s1_sid1),
        target_quals: Vec::new(),
        whens: vec![BoundMergeWhen {
            match_kind: MergeMatchKind::Matched,
            condition: None,
            action: MergeActionKind::Delete,
        }],
        returning: Vec::new(),
        action_rt: 4,
        old_rt: 5,
        new_rt: 6,
    };
    let node = plan_merge(&mut st, &merge)?;
    let NodeKind::ModifyTable(mt) = node.kind else {
        return Err(PgError::internal("expected ModifyTable"));
    };
    let spec = mt.merge.ok_or_else(|| PgError::internal("expected MergeSpec"))?;
    let marker = mt.input.vars.get(spec.source_marker_slot as usize).cloned();
    assert!(
        matches!(marker.as_ref().map(|e| &e.kind), Some(ExprKind::Column(c)) if c.rt_index == 2 && c.attnum == planner::ROWID_ATTNUM),
        "expected source marker to be s2.ctid, got {marker:?}"
    );
    Ok(())
}
