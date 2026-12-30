use super::*;
use super::rewrite::put;
use crate::simplify::split_conjuncts;
use crate::context::{PlanContext, PlanOptions};
use pgarbor_catalog::model::RelKind;
use pgarbor_catalog::testing;
use pgarbor_sql::ir::{
    AccessNeeded, AssignTarget, Assignment, BoundMergeWhen, BoundValues, ColumnMark, RangeColumn, TargetTable,
};
use pgarbor_types::{Datum, TypeId};

fn with_state<T>(f: impl FnOnce(&mut PlannerState<'_>) -> Result<T>) -> Result<T> {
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
    f(&mut st)
}

fn dummy_table() -> TargetTable {
    TargetTable {
        oid: 16384,
        namespace: 2200,
        schema: "public".into(),
        name: "t".into(),
        kind: RelKind::Table,
        columns: Vec::new(),
        checks: Vec::new(),
        wco: Vec::new(),
        check_as: None,
        requires: Vec::new(),
    }
}

fn col_meta(name: &str, ty: TypeId) -> RangeColumn {
    RangeColumn { name: name.into(), ty, dropped: false, mark: ColumnMark::Plain }
}

fn merge_with_values(match_kind: MergeMatchKind, action: MergeActionKind) -> BoundMerge {
    BoundMerge {
        target: dummy_table(),
        target_rt: 1,
        range_table: vec![
            RangeEntry {
                alias: "t".into(),
                written_alias: false,
                visible: true,
                kind: RangeKind::Relation {
                    oid: 16384,
                    schema: "public".into(),
                    name: "t".into(),
                    rel_kind: RelKind::Table,
                    only: false,
                    pseudo: None,
                    sample: None,
                },
                columns: vec![col_meta("id", TypeId::INT4), col_meta("v", TypeId::INT4)],
                lateral: false,
                access: AccessNeeded::default(),
            },
            RangeEntry {
                alias: "s".into(),
                written_alias: false,
                visible: true,
                kind: RangeKind::Values {
                    values: BoundValues {
                        rows: vec![vec![
                            BoundExpr::constant(Datum::Int4(10), TypeId::INT4),
                            BoundExpr::constant(Datum::Int4(99), TypeId::INT4),
                        ]],
                        types: vec![TypeId::INT4, TypeId::INT4],
                    },
                },
                columns: vec![col_meta("id", TypeId::INT4), col_meta("v", TypeId::INT4)],
                lateral: false,
                access: AccessNeeded::default(),
            },
        ],
        ctes: Vec::new(),
        source: FromItem::Range(2),
        join_condition: BoundExpr::column(0, 2, 1, TypeId::INT4),
        target_quals: Vec::new(),
        whens: vec![BoundMergeWhen { match_kind, condition: None, action }],
        returning: vec![TargetEntry {
            expr: BoundExpr::column(0, 2, 2, TypeId::INT4),
            name: "v".into(),
            junk: false,
            origin: None,
        }],
        action_rt: 3,
        old_rt: 4,
        new_rt: 5,
    }
}

#[test]
fn pull_up_merge_inlines_single_row_values_on_inner_join() -> Result<()> {
    with_state(|st| {
        let assign = Assignment {
            targets: vec![AssignTarget { attnum: 2, name: "v".into(), ty: TypeId::INT4 }],
            value: BoundExpr::column(0, 2, 2, TypeId::INT4),
        };
        let m = merge_with_values(MergeMatchKind::Matched, MergeActionKind::Update { assignments: vec![assign] });
        let out = pull_up_merge(st, &m)?.ok_or_else(|| PgError::internal("expected pulled merge"))?;
        assert!(matches!(out.join_condition.kind, ExprKind::Const(Datum::Int4(10))));
        assert!(matches!(out.returning[0].expr.kind, ExprKind::Const(Datum::Int4(99))));
        let MergeActionKind::Update { assignments } = &out.whens[0].action else {
            return Err(PgError::internal("expected update"));
        };
        assert!(matches!(assignments[0].value.kind, ExprKind::Const(Datum::Int4(99))));
        Ok(())
    })
}

#[test]
fn pull_up_merge_wraps_nullable_source_values_in_computed_phv() -> Result<()> {
    with_state(|st| {
        let m = merge_with_values(MergeMatchKind::NotMatchedBySource, MergeActionKind::Delete);
        let out = pull_up_merge(st, &m)?.ok_or_else(|| PgError::internal("expected pulled merge"))?;
        // Source is on the nullable side of LEFT JOIN: constant expressions must stay wrapped in Computed (PHV).
        assert!(matches!(&out.range_table[1].kind, RangeKind::Computed { exprs, members } if !exprs.is_empty() && !members.is_empty()));
        assert!(matches!(out.returning[0].expr.kind, ExprKind::Column(c) if c.rt_index == 2 && c.attnum == 2));
        Ok(())
    })
}

#[test]
fn pull_up_merge_skips_target_subquery_and_bails_when_where_escapes() -> Result<()> {
    with_state(|st| {
        let mut m = merge_with_values(MergeMatchKind::NotMatchedByTarget, MergeActionKind::DoNothing);
        let mut sub = BoundSelect::empty();
        sub.where_ = Some(BoundExpr::bool_const(false));
        sub.target_list = vec![
            TargetEntry { expr: BoundExpr::constant(Datum::Int4(1), TypeId::INT4), name: "id".into(), junk: false, origin: None },
            TargetEntry { expr: BoundExpr::constant(Datum::Int4(2), TypeId::INT4), name: "v".into(), junk: false, origin: None },
        ];
        m.range_table[1].kind = RangeKind::Subquery {
            query: Box::new(BoundQuery {
                ctes: Vec::new(),
                body: QueryBody::Select(Box::new(sub)),
                output: Vec::new(),
                order_by: Vec::new(),
                limit: None,
                offset: None,
                limit_with_ties: false,
                limit_all: false,
                locking: Vec::new(),
            }),
        };
        // On source LEFT JOIN target, a WHERE on source cannot be pushed into ON, so pull_up_merge bails out.
        assert!(pull_up_merge(st, &m)?.is_none());
        Ok(())
    })
}

#[test]
fn pull_up_allows_sublink_outputs_with_outer_grouping_and_plain_group_by() -> Result<()> {
    with_state(|st| {
        let sublink_query = BoundQuery {
            ctes: Vec::new(),
            body: QueryBody::Select(Box::new(BoundSelect {
                target_list: vec![TargetEntry {
                    expr: BoundExpr::constant(Datum::Int4(1), TypeId::INT4),
                    name: "?column?".into(),
                    junk: false,
                    origin: None,
                }],
                ..BoundSelect::empty()
            })),
            output: vec![pgarbor_sql::ir::OutputColumn {
                name: "?column?".into(),
                ty: TypeId::INT4,
                origin: None,
            }],
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_with_ties: false,
            limit_all: false,
            locking: Vec::new(),
        };
        let sublink_expr = BoundExpr::new(
            ExprKind::SubLink(Box::new(pgarbor_sql::ir::SubLink {
                kind: pgarbor_sql::ir::SubLinkKind::Scalar,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                subquery: std::sync::Arc::new(sublink_query),
            })),
            TypeId::INT4,
        );
        let grouping_sub = BoundQuery {
            ctes: Vec::new(),
            body: QueryBody::Select(Box::new(BoundSelect {
                target_list: vec![TargetEntry {
                    expr: BoundExpr::new(
                        ExprKind::Grouping(Box::new(pgarbor_sql::ir::GroupingExpr {
                            args: vec![0],
                            exprs: Vec::new(),
                            mask_slot: None,
                            levels_up: 1,
                        })),
                        TypeId::INT4,
                    ),
                    name: "grouping".into(),
                    junk: false,
                    origin: None,
                }],
                ..BoundSelect::empty()
            })),
            output: vec![pgarbor_sql::ir::OutputColumn {
                name: "grouping".into(),
                ty: TypeId::INT4,
                origin: None,
            }],
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_with_ties: false,
            limit_all: false,
            locking: Vec::new(),
        };
        let grouping_expr = BoundExpr::new(
            ExprKind::SubLink(Box::new(pgarbor_sql::ir::SubLink {
                kind: pgarbor_sql::ir::SubLinkKind::Scalar,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                subquery: std::sync::Arc::new(grouping_sub),
            })),
            TypeId::INT4,
        );
        let mut sel = BoundSelect::empty();
        sel.range_table = vec![RangeEntry {
            alias: "v".into(),
            written_alias: false,
            visible: true,
            kind: RangeKind::Values {
                values: BoundValues { rows: vec![vec![sublink_expr.clone()]], types: vec![TypeId::INT4] },
            },
            columns: vec![col_meta("v1", TypeId::INT4)],
            lateral: false,
            access: AccessNeeded::default(),
        }];
        sel.from = vec![FromItem::Range(1)];
        sel.target_list = vec![
            TargetEntry { expr: grouping_expr, name: "grouping".into(), junk: false, origin: None },
            TargetEntry { expr: BoundExpr::column(0, 1, 1, TypeId::INT4), name: "v1".into(), junk: true, origin: None },
        ];
        sel.group_by.exprs = vec![1];
        let pulled = pull_up_subqueries(st, &sel)?.ok_or_else(|| PgError::internal("expected VALUES sublink pull-up"))?;
        assert!(pulled.from.is_empty());
        assert_eq!(pulled.target_list[1].expr, sublink_expr);
        Ok(())
    })
}

#[test]
fn pull_up_merge_drops_inner_joined_fromless_subquery_without_one_row() -> Result<()> {
    with_state(|st| {
        let mut m = merge_with_values(MergeMatchKind::Matched, MergeActionKind::Delete);
        m.range_table.push(RangeEntry {
            alias: "pt1".into(),
            written_alias: false,
            visible: true,
            kind: RangeKind::Relation {
                oid: 16385,
                schema: "public".into(),
                name: "pt1".into(),
                rel_kind: RelKind::Table,
                only: false,
                pseudo: None,
                sample: None,
            },
            columns: vec![col_meta("a", TypeId::INT4)],
            lateral: false,
            access: AccessNeeded::default(),
        });
        m.range_table[1].kind = RangeKind::Subquery {
            query: Box::new(BoundQuery {
                ctes: Vec::new(),
                body: QueryBody::Select(Box::new(BoundSelect {
                    target_list: vec![TargetEntry {
                        expr: BoundExpr::constant(Datum::Int4(1), TypeId::INT4),
                        name: "pid".into(),
                        junk: false,
                        origin: None,
                    }],
                    ..BoundSelect::empty()
                })),
                output: Vec::new(),
                order_by: Vec::new(),
                limit: None,
                offset: None,
                limit_with_ties: false,
                limit_all: false,
                locking: Vec::new(),
            }),
        };
        m.range_table[1].columns = vec![col_meta("pid", TypeId::INT4)];
        m.source = FromItem::Join(Box::new(JoinItem {
            kind: JoinKind::Inner,
            left: FromItem::Range(2),
            right: FromItem::Range(3),
            quals: Some(BoundExpr::column(0, 2, 1, TypeId::INT4)),
            using: Vec::new(),
            using_alias: None,
            alias: None,
        }));
        m.returning.clear();
        let out = pull_up_merge(st, &m)?.ok_or_else(|| PgError::internal("expected pulled merge"))?;
        assert_eq!(out.source, FromItem::Range(3));
        assert!(out.range_table.iter().all(|r| r.alias != "*RESULT*"));
        Ok(())
    })
}

#[test]
fn references_visit_descends_into_grouping_exprs() -> Result<()> {
    let mut grp = BoundExpr::new(
        ExprKind::Grouping(Box::new(pgarbor_sql::ir::GroupingExpr {
            args: vec![0],
            exprs: vec![BoundExpr::column(0, 2, 1, TypeId::INT4)],
            mask_slot: None,
            levels_up: 0,
        })),
        TypeId::INT4,
    );
    let mut hits = 0usize;
    let mut refs = References {
        rt: 2,
        f: &mut |e, depth, _| {
            assert_eq!(depth, 0);
            assert!(matches!(&e.kind, ExprKind::Column(c) if c.rt_index == 2 && c.attnum == 1));
            hits += 1;
            Ok(false)
        },
        cast_f: None,
    };
    refs.visit(&mut grp, 0, Seen::Plain)?;
    assert_eq!(hits, 1);

    let mut other = References {
        rt: 9,
        f: &mut |_, _, _| {
            hits += 1;
            Ok(false)
        },
        cast_f: None,
    };
    other.visit(&mut grp, 0, Seen::Plain)?;
    assert_eq!(hits, 1);
    Ok(())
}

#[test]
fn named_follows_computed_phv_members_for_lateral_same_oj() {
    // t1 LEFT JOIN ((t2 LEFT JOIN t3) INNER JOIN ss2) where ss1 (Computed over t3) is referenced
    // by ss2 (subselect:2601): t3 is nulled by both t1 LJ and t2 LJ, so ss1.x follows ss2.
    let mut sel = BoundSelect::empty();
    let entry = |alias: &str, kind: RangeKind| RangeEntry {
        alias: alias.into(),
        written_alias: false,
        visible: true,
        kind,
        columns: vec![col_meta("q1", TypeId::INT8)],
        lateral: false,
        access: AccessNeeded::default(),
    };
    let rel = RangeKind::Relation {
        oid: 16384,
        schema: "public".into(),
        name: "int8_tbl".into(),
        rel_kind: RelKind::Table,
        only: false,
        pseudo: None,
        sample: None,
    };
    sel.range_table = vec![
        entry("t1", rel.clone()),
        entry("t2", rel.clone()),
        entry("t3", rel.clone()),
        entry("ss1", RangeKind::Computed { exprs: vec![(1, BoundExpr::column(0, 3, 1, TypeId::INT8))], members: vec![3] }),
        entry("ss2", rel),
    ];
    sel.from = vec![FromItem::Join(Box::new(JoinItem {
        kind: JoinKind::Left,
        left: FromItem::Range(1),
        right: FromItem::Join(Box::new(JoinItem {
            kind: JoinKind::Inner,
            left: FromItem::Join(Box::new(JoinItem {
                kind: JoinKind::Left,
                left: FromItem::Range(2),
                right: FromItem::Range(3),
                quals: None,
                using: Vec::new(),
                using_alias: None,
                alias: None,
            })),
            right: FromItem::Range(5),
            quals: None,
            using: Vec::new(),
            using_alias: None,
            alias: None,
        })),
        quals: None,
        using: Vec::new(),
        using_alias: None,
        alias: None,
    }))];
    let phv_col = BoundExpr::column(0, 4, 1, TypeId::INT8);
    let res = named(&sel, 5, &[phv_col.clone()], &[5]);
    assert!(!res.nulled[0], "ss1 (over t3) is under the same outer join as ss2 and must not re-wrap");

    // When ss2 is instead on the nullable side of t2 LJ (t1 LJ ((t2 LJ t3) LEFT JOIN ss2)),
    // t2 LJ_outer nulls ss2 without nulling t3, so ss1.x MUST be wrapped (subselect:2680).
    let mut sel_left = sel;
    if let FromItem::Join(j1) = &mut sel_left.from[0]
        && let FromItem::Join(j2) = &mut j1.right
    {
        j2.kind = JoinKind::Left;
    }
    let res_left = named(&sel_left, 5, &[phv_col], &[5]);
    assert!(res_left.nulled[0], "ss2 nulled by an outer join not nulling t3 must re-wrap ss1");
}

#[test]
fn merge_and_put_prepend_pulled_up_subquery_quals() -> Result<()> {
    let rel = RangeKind::Relation {
        oid: 16384,
        schema: "public".into(),
        name: "sl".into(),
        rel_kind: RelKind::Table,
        only: false,
        pseudo: None,
        sample: None,
    };
    let entry = |alias: &str, kind: RangeKind| RangeEntry {
        alias: alias.into(),
        written_alias: false,
        visible: true,
        kind,
        columns: vec![col_meta("a", TypeId::INT4), col_meta("c", TypeId::INT4)],
        lateral: false,
        access: AccessNeeded::default(),
    };
    let not_null = |rt: u32, attnum: i16| {
        BoundExpr::new(
            ExprKind::NullTest(Box::new(pgarbor_sql::ir::NullTest {
                arg: BoundExpr::column(0, rt, attnum, TypeId::INT4),
                is_null: false,
                row_semantics: false,
            })),
            TypeId::BOOL,
        )
    };
    let mut above = vec![not_null(2, 1)];
    let mut new = Some((vec![FromItem::Range(3)], vec![not_null(3, 2)]));
    let out = put(FromItem::Range(1), 1, &mut new, &mut above);
    assert_eq!(out, Some(FromItem::Range(3)));
    assert_eq!(above, vec![not_null(3, 2), not_null(2, 1)], "put() must prepend child quals");

    let mut sub = BoundSelect::empty();
    sub.range_table = vec![entry("sl", rel.clone())];
    sub.from = vec![FromItem::Range(1)];
    sub.where_ = Some(not_null(1, 2));
    sub.target_list = vec![
        TargetEntry { expr: BoundExpr::column(0, 1, 1, TypeId::INT4), name: "a".into(), junk: false, origin: None },
        TargetEntry { expr: BoundExpr::column(0, 1, 2, TypeId::INT4), name: "c".into(), junk: false, origin: None },
    ];
    let mut sel = BoundSelect::empty();
    sel.range_table = vec![
        entry(
            "s",
            RangeKind::Subquery {
                query: Box::new(BoundQuery {
                    ctes: Vec::new(),
                    body: QueryBody::Select(Box::new(sub)),
                    output: Vec::new(),
                    order_by: Vec::new(),
                    limit: None,
                    offset: None,
                    limit_with_ties: false,
                    limit_all: false,
                    locking: Vec::new(),
                }),
            },
        ),
        entry("t", rel),
    ];
    sel.from = vec![FromItem::Range(1), FromItem::Range(2)];
    sel.where_ = Some(not_null(2, 1));
    sel.target_list = vec![TargetEntry {
        expr: BoundExpr::column(0, 1, 1, TypeId::INT4),
        name: "a".into(),
        junk: false,
        origin: None,
    }];
    with_state(|st| {
        let pulled = pull_up_subqueries(st, &sel)?.ok_or_else(|| PgError::internal("expected pull-up"))?;
        let conj = split_conjuncts(pulled.where_.ok_or_else(|| PgError::internal("missing WHERE"))?);
        assert_eq!(conj, vec![not_null(3, 2), not_null(2, 1)], "merge() must prepend subquery quals");
        Ok(())
    })
}

#[test]
fn merge_keeps_lateral_outer_qual_inside_pulled_up_subtree() -> Result<()> {
    let rel = RangeKind::Relation {
        oid: 16384,
        schema: "public".into(),
        name: "int8_tbl".into(),
        rel_kind: RelKind::Table,
        only: false,
        pseudo: None,
        sample: None,
    };
    let entry = |alias: &str, kind: RangeKind, lateral: bool| RangeEntry {
        alias: alias.into(),
        written_alias: false,
        visible: true,
        kind,
        columns: vec![col_meta("q1", TypeId::INT8), col_meta("q2", TypeId::INT8)],
        lateral,
        access: AccessNeeded::default(),
    };
    let eq_op = pgarbor_sql::ir::OpRef {
        op: 410,
        proc: 467,
        name: "=".into(),
        volatility: pgarbor_types::catalog_data::Volatility::Immutable,
        strict: true,
        collation: 0,
    };
    let mut sub = BoundSelect::empty();
    sub.range_table = vec![entry("t3", rel.clone(), false)];
    sub.from = vec![FromItem::Range(1)];
    sub.where_ = Some(BoundExpr::new(
        ExprKind::Op(Box::new(pgarbor_sql::ir::OpExpr {
            op: eq_op,
            args: vec![BoundExpr::column(1, 2, 1, TypeId::INT8), BoundExpr::column(1, 2, 2, TypeId::INT8)],
        })),
        TypeId::BOOL,
    ));
    sub.target_list = vec![
        TargetEntry { expr: BoundExpr::column(0, 1, 1, TypeId::INT8), name: "q1".into(), junk: false, origin: None },
        TargetEntry { expr: BoundExpr::column(0, 1, 2, TypeId::INT8), name: "q2".into(), junk: false, origin: None },
    ];
    let mut sel = BoundSelect::empty();
    sel.range_table = vec![
        entry("t1", rel.clone(), false),
        entry("t2", rel, false),
        entry(
            "ss",
            RangeKind::Subquery {
                query: Box::new(BoundQuery {
                    ctes: Vec::new(),
                    body: QueryBody::Select(Box::new(sub)),
                    output: Vec::new(),
                    order_by: Vec::new(),
                    limit: None,
                    offset: None,
                    limit_with_ties: false,
                    limit_all: false,
                    locking: Vec::new(),
                }),
            },
            true,
        ),
    ];
    sel.from = vec![
        FromItem::Join(Box::new(JoinItem {
            kind: JoinKind::Left,
            left: FromItem::Range(1),
            right: FromItem::Range(2),
            quals: None,
            using: Vec::new(),
            using_alias: None,
            alias: None,
        })),
        FromItem::Range(3),
    ];
    sel.target_list = vec![TargetEntry {
        expr: BoundExpr::column(0, 1, 1, TypeId::INT8),
        name: "q1".into(),
        junk: false,
        origin: None,
    }];
    with_state(|st| {
        let pulled = pull_up_subqueries(st, &sel)?.ok_or_else(|| PgError::internal("expected lateral pull-up"))?;
        assert!(pulled.where_.is_none(), "lateral qual must stay in pulled-up subtree, not outer WHERE");
        assert!(matches!(&pulled.from[1], FromItem::Join(j) if j.kind == JoinKind::Inner && j.quals.is_some()));
        Ok(())
    })
}
