use super::*;
use crate::context::{PlanContext, PlanOptions};
use crate::optimizer::initsplan::{Entry, Problem};
use crate::optimizer::pathnodes::{RelOptInfo, RelOptKind};

#[test]
fn get_loop_count_skips_dummy_and_uses_parent_rel_rows() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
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
    let lp = Rc::new(LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: 1,
            source: ScanSource::OneRow,
            quals: Vec::new(),
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    });
    let mk_entry = |rows| {
        Some(Entry {
            plan: (*lp).clone(),
            quals: Vec::new(),
            joins: Vec::new(),
            nulled_by: Relids::EMPTY,
            reads: Vec::new(),
            reads_directly: Relids::EMPTY,
            reads_all: Relids::EMPTY,
            read_by: Relids::EMPTY,
            rows,
            node: None,
            others: Vec::new(),
            partial: Vec::new(),
            inherits: false,
        })
    };
    let p = Problem {
        level: 0,
        entries: vec![None, mk_entry(1.0), mk_entry(25.0), mk_entry(50.0)],
        nulls: super::super::relids::NullSets::new(),
        base: Relids::one(1).with(2).with(3),
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: Vec::new(),
        domains: Vec::new(),
        classes: Default::default(),
        ops: Default::default(),
        computed: Vec::new(),
        join_scopes: Vec::new(),
        seen: Default::default(),
        needed: Default::default(),
        needed_order: Vec::new(),
        security: 0,
        last_serial: 0,
        waiting: [Vec::new(), Vec::new(), Vec::new()],
        limits: (0, 0),
        shares: None,
        view: None,
    };
    let mut root = PlannerInfo::new(p, lp, &crate::paths::Goal::default());
    let r2 = root.add_rel(RelOptInfo::new(RelOptKind::Base, Relids::one(2), 12.0, 8.0));
    root.join_rel_hash.insert(Relids::one(2), r2);
    root.mark_dummy_rel(r2);
    let r3 = root.add_rel(RelOptInfo::new(RelOptKind::Base, Relids::one(3), 8.0, 8.0));
    root.join_rel_hash.insert(Relids::one(3), r3);
    // Dummy rel 2 must be ignored instead of falling back to entry.rows (25.0),
    // and non-dummy rel 3 uses parent rel rows (8.0) rather than stale entry.rows (50.0).
    assert_eq!(root.get_loop_count(&st, 1, Relids::one(2))?, 1.0);
    assert_eq!(root.get_loop_count(&st, 1, Relids::one(2).with(3))?, 8.0);
    // Active parent_outer_rows frame raises child loop count (8.0 -> 20.0) without shrinking it.
    {
        let mut frame = std::collections::HashMap::new();
        frame.insert((0, 3), 20.0);
        let _guard = crate::partitionwise::push_parent_rows_for_test(frame);
        assert_eq!(root.get_loop_count(&st, 1, Relids::one(3))?, 20.0);
    }
    {
        let mut frame = std::collections::HashMap::new();
        frame.insert((0, 3), 3.0);
        let _guard = crate::partitionwise::push_parent_rows_for_test(frame);
        assert_eq!(root.get_loop_count(&st, 1, Relids::one(3))?, 8.0);
    }
    Ok(())
}

#[test]
fn reads_dropped_semijoin_col_drops_non_key_and_keeps_key() -> Result<()> {
    use super::super::initsplan::{Clause, Special, UniqueBy};
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let lp = Rc::new(LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: 1,
            source: ScanSource::OneRow,
            quals: Vec::new(),
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    });
    let mk_clause = |expr: BoundExpr, relids: Relids| Clause {
        expr,
        relids,
        required: Relids::EMPTY,
        incompatible: Relids::EMPTY,
        outer: Relids::EMPTY,
        filters: false,
        has_clone: false,
        is_clone: false,
        constant: false,
        security: 0,
        left: Relids::EMPTY,
        right: Relids::EMPTY,
        joins: true,
        families: Rc::new(Vec::new()),
        hashes: true,
        left_class: None,
        right_class: None,
        made_for: None,
        serial: 0,
        selectivity: None,
    };
    let kept_col = BoundExpr::column(0, 2, 1, TypeId::INT4);
    let same_col = BoundExpr::column(0, 2, 2, TypeId::INT4);
    let dropped_col = BoundExpr::column(0, 3, 1, TypeId::INT4);
    let mk_special = |hashes: bool| Special {
        kind: Kind::Semi,
        id: 0,
        min_left: Relids::one(1),
        read_left: Relids::one(1),
        min_right: Relids::one(2).with(3),
        left: Relids::one(1),
        right: Relids::one(2).with(3),
        above_left: Relids::EMPTY,
        above_right: Relids::EMPTY,
        below_left: Relids::EMPTY,
        below_right: Relids::EMPTY,
        strict: true,
        unique: Some(UniqueBy {
            exprs: vec![kept_col.clone()],
            ops: vec![0],
            sorts: false,
            hashes,
            same: vec![same_col.clone()],
        }),
    };
    let mk_root = |hashes: bool| {
        let p = Problem {
            level: 0,
            entries: vec![None, None, None, None],
            nulls: super::super::relids::NullSets::new(),
            base: Relids::one(1).with(2).with(3),
            outer: Relids::EMPTY,
            specials: vec![mk_special(hashes)],
            fixed: Relids::EMPTY,
            clauses: vec![
                mk_clause(kept_col.clone(), Relids::one(1).with(2)),
                mk_clause(same_col.clone(), Relids::one(1).with(2)),
                mk_clause(dropped_col.clone(), Relids::one(1).with(3)),
            ],
            domains: Vec::new(),
            classes: Default::default(),
            ops: Default::default(),
            computed: Vec::new(),
            join_scopes: Vec::new(),
            seen: Default::default(),
            needed: Default::default(),
            needed_order: Vec::new(),
            security: 0,
            last_serial: 0,
            waiting: [Vec::new(), Vec::new(), Vec::new()],
            limits: (0, 0),
            shares: None,
            view: None,
        };
        let _ = &env;
        PlannerInfo::new(p, Rc::clone(&lp), &crate::paths::Goal::default())
    };
    let hash_root = mk_root(true);
    let rhs = Relids::one(2).with(3);
    assert!(!hash_root.reads_dropped_semijoin_col(1, 0, rhs));
    assert!(!hash_root.reads_dropped_semijoin_col(1, 1, rhs));
    assert!(hash_root.reads_dropped_semijoin_col(1, 2, rhs));
    // When `by.hashes` is false (`DistinctNode` fallback keeps all input vars), do not reject.
    let sort_root = mk_root(false);
    assert!(!sort_root.reads_dropped_semijoin_col(1, 2, rhs));
    Ok(())
}

#[test]
fn get_baserel_parampathinfo_skips_redundant_broken_const_ec_join() -> Result<()> {
    use super::super::initsplan::Entry;
    use pgarbor_types::Datum;

    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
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
    let lp = Rc::new(LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: 1,
            source: ScanSource::OneRow,
            quals: Vec::new(),
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    });
    let mk_entry = |quals: Vec<usize>, joins: Vec<usize>| {
        Some(Entry {
            plan: (*lp).clone(),
            quals,
            joins,
            nulled_by: Relids::EMPTY,
            reads: Vec::new(),
            reads_directly: Relids::EMPTY,
            reads_all: Relids::EMPTY,
            read_by: Relids::EMPTY,
            rows: 1.0,
            node: None,
            others: Vec::new(),
            partial: Vec::new(),
            inherits: false,
        })
    };
    let mut p = Problem {
        level: 0,
        entries: vec![None, mk_entry(vec![], vec![0]), mk_entry(vec![1], vec![0])],
        nulls: super::super::relids::NullSets::new(),
        base: Relids::one(1).with(2),
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: Vec::new(),
        domains: Vec::new(),
        classes: Default::default(),
        ops: Default::default(),
        computed: Vec::new(),
        join_scopes: Vec::new(),
        seen: Default::default(),
        needed: Default::default(),
        needed_order: Vec::new(),
        security: 0,
        last_serial: 0,
        waiting: [Vec::new(), Vec::new(), Vec::new()],
        limits: (0, 0),
        shares: None,
        view: None,
    };
    let ec1_f1 = BoundExpr::column(0, 1, 2, TypeId::INT8);
    let ss1_x = BoundExpr::column(0, 2, 1, TypeId::INT8);
    let c42 = BoundExpr::constant(Datum::Int8(42), TypeId::INT8);
    let join_expr = super::super::equivclass::operation(&env, 410, 0, ss1_x.clone(), ec1_f1)
        .ok_or_else(|| PgError::internal("missing int8eq"))?;
    let const_expr = super::super::equivclass::operation(&env, 410, 0, ss1_x, c42)
        .ok_or_else(|| PgError::internal("missing int8eq"))?;
    let j = p.condition(&st, join_expr, Relids::one(1).with(2));
    let k = p.condition(&st, const_expr, Relids::one(2));
    assert!(p.equate(&st, j, 0)?.is_none());
    assert!(p.equate(&st, k, 0)?.is_none());
    p.clauses[0].left_class = Some(0);
    p.clauses[0].right_class = Some(0);
    p.clauses[1].left_class = Some(0);
    p.clauses[1].right_class = Some(0);
    p.entries[1].as_mut().expect("e1").joins = vec![0];
    p.entries[2].as_mut().expect("e2").joins = vec![0];
    p.entries[2].as_mut().expect("e2").quals = vec![1];
    let root = PlannerInfo::new(p, Rc::clone(&lp), &crate::paths::Goal::default());
    // Rel 2 already has `ss1.x = 42` in the same has_const EC -> join clause 0 is redundant.
    assert!(root.redundant_with_ec_const(0, 2, Relids::one(2)));
    // Rel 1 has no base qual from that EC -> join clause 0 must NOT be dropped (equivclass:210).
    assert!(!root.redundant_with_ec_const(0, 1, Relids::one(1)));
    Ok(())
}

#[test]
fn generate_implied_equalities_for_columns_matches_expression_index() -> Result<()> {
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec, IndexKeySpec, IndexSpec};
    use pgarbor_catalog::model::index::IndexMethod;
    use pgarbor_catalog::model::relation::{Persistence, RelKind};
    use pgarbor_catalog::model::StoredExpr;
    use pgarbor_catalog::testing;

    let (mut kv, env) = testing::bootstrapped()?;
    let tspec = CreateTableSpec {
        namespace: 2200,
        name: "prt1_e_test".to_string(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::INT4)],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let mut table_oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let tbl = t.create_table(&tspec)?.expect("table").table;
        table_oid = tbl;
        t.create_index(&IndexSpec {
            table: tbl,
            name: Some("prt1_e_test_expr_idx".to_string()),
            method: IndexMethod::Btree,
            user_am: 0,
            unique: false,
            keys: vec![IndexKeySpec {
                column: None,
                expr: Some(StoredExpr::new("((a + b) / 2)")),
                expr_func_name: None,
                expr_type: Some(TypeId::INT4),
                opclass: None,
                opclass_options: Vec::new(),
                collation: None,
                expr_collation: 0,
                descending: false,
                sort_written: false,
                nulls_first: None,
            }],
            include: Vec::new(),
            predicate: None,
            options: Vec::new(),
            nulls_not_distinct: false,
            if_not_exists: false,
            concurrently: false,
            only: false,
            tablespace: None,
        })?;
        Ok(())
    })?;
    let indexes = crate::system_index::indexes_of(&env, table_oid);
    assert_eq!(indexes.len(), 1);
    assert!(indexes[0].referenced_columns().is_empty());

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
    let stored = StoredExpr::new("((a + b) / 2)");
    let expr = crate::bitmap::key_expr(&mut st, &stored, table_oid, 1)?.expect("bound key expr");
    let rhs = BoundExpr::column(0, 2, 2, TypeId::INT4);
    let eq_expr = super::super::equivclass::operation(&env, 96, 0, expr.clone(), rhs.clone())
        .ok_or_else(|| PgError::internal("missing int4eq"))?;

    let lp = Rc::new(LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: 1,
            source: ScanSource::OneRow,
            quals: Vec::new(),
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    });
    let mk_entry = |rt: u32| {
        let mut plan = (*lp).clone();
        if let LogicalNode::Scan(s) = &mut plan.node {
            s.rt_index = rt;
        }
        plan.rels = vec![rt];
        Some(Entry {
            plan,
            quals: Vec::new(),
            joins: Vec::new(),
            nulled_by: Relids::EMPTY,
            reads: Vec::new(),
            reads_directly: Relids::EMPTY,
            reads_all: Relids::EMPTY,
            read_by: Relids::EMPTY,
            rows: 1.0,
            node: None,
            others: Vec::new(),
            partial: Vec::new(),
            inherits: false,
        })
    };
    let mut p = Problem {
        level: 0,
        entries: vec![None, mk_entry(1), mk_entry(2)],
        nulls: super::super::relids::NullSets::new(),
        base: Relids::one(1).with(2),
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: Vec::new(),
        domains: vec![Relids::one(1).with(2)],
        classes: Default::default(),
        ops: Default::default(),
        computed: Vec::new(),
        join_scopes: Vec::new(),
        seen: Default::default(),
        needed: Default::default(),
        needed_order: Vec::new(),
        security: 0,
        last_serial: 0,
        waiting: [Vec::new(), Vec::new(), Vec::new()],
        limits: (0, 0),
        shares: None,
        view: None,
    };
    let c = p.condition(&st, eq_expr, Relids::one(1).with(2));
    assert!(p.equate(&st, c, 0)?.is_none());
    let mut root = PlannerInfo::new(p, Rc::clone(&lp), &crate::paths::Goal::default());
    let mut r1 = RelOptInfo::new(RelOptKind::Base, Relids::one(1), 10.0, 8.0);
    r1.relid = 1;
    let rel1 = root.add_rel(r1);
    let table_ref = TableRef {
        oid: table_oid,
        schema: "public".to_string(),
        name: "prt1_e_test".to_string(),
        alias: "prt1_e_test".to_string(),
        ncols: 2,
        col_types: vec![TypeId::INT4, TypeId::INT4],
        check_as: None,
        select_cols: Vec::new(),
        select_acl: None,
    };
    let matched = root.generate_implied_equalities_for_columns(&mut st, rel1, 1, &table_ref, Relids::EMPTY)?;
    assert_eq!(matched.len(), 1);
    assert_eq!(root.p.clauses[matched[0]].operands(), Some((&expr, &rhs)));
    Ok(())
}

#[test]
fn scanned_for_index_orders_join_cond_first_and_base_filter_first() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let base_cond = super::super::equivclass::operation(
        &env,
        97,
        0,
        BoundExpr::column(0, 1, 1, TypeId::INT4),
        BoundExpr::constant(pgarbor_types::Datum::Int4(42), TypeId::INT4),
    )
    .ok_or_else(|| PgError::internal("missing int4lt"))?;
    let base_filter = BoundExpr::new(
        ExprKind::NullTest(Box::new(pgarbor_sql::ir::NullTest {
            arg: BoundExpr::column(0, 1, 2, TypeId::INT4),
            is_null: false,
            row_semantics: false,
        })),
        TypeId::BOOL,
    );
    let join_cond = super::super::equivclass::operation(
        &env,
        96,
        0,
        BoundExpr::column(0, 1, 1, TypeId::INT4),
        BoundExpr::constant(pgarbor_types::Datum::Int4(11), TypeId::INT4),
    )
    .ok_or_else(|| PgError::internal("missing int4eq"))?;
    let join_filter = super::super::equivclass::operation(
        &env,
        96,
        0,
        BoundExpr::column(0, 1, 2, TypeId::INT4),
        BoundExpr::column(0, 2, 2, TypeId::INT4),
    )
    .ok_or_else(|| PgError::internal("missing int4eq"))?;
    let lp = Rc::new(LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: 1,
            source: ScanSource::OneRow,
            quals: vec![base_cond.clone(), base_filter.clone()],
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    });
    let p = Problem {
        level: 0,
        entries: vec![
            None,
            Some(Entry {
                plan: (*lp).clone(),
                quals: Vec::new(),
                joins: Vec::new(),
                nulled_by: Relids::EMPTY,
                reads: Vec::new(),
                reads_directly: Relids::EMPTY,
                reads_all: Relids::EMPTY,
                read_by: Relids::EMPTY,
                rows: 1.0,
                node: None,
                others: Vec::new(),
                partial: Vec::new(),
                inherits: false,
            }),
        ],
        nulls: super::super::relids::NullSets::new(),
        base: Relids::one(1),
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: Vec::new(),
        domains: Vec::new(),
        classes: Default::default(),
        ops: Default::default(),
        computed: Vec::new(),
        join_scopes: Vec::new(),
        seen: Default::default(),
        needed: Default::default(),
        needed_order: Vec::new(),
        security: 0,
        last_serial: 0,
        waiting: [Vec::new(), Vec::new(), Vec::new()],
        limits: (0, 0),
        shares: None,
        view: None,
    };
    let mut root = PlannerInfo::new(p, Rc::clone(&lp), &crate::paths::Goal::default());
    let rel = root.add_rel(RelOptInfo::new(RelOptKind::Base, Relids::one(1), 1.0, 4.0));
    let checks = vec![join_cond.clone(), join_filter.clone()];
    let by = vec![base_cond.clone(), join_cond.clone()];
    let Some(Scanned::Table(plan)) = root.scanned_for_index(rel, 1, &checks, &by)? else {
        return Err(PgError::internal("expected table scan"));
    };
    let LogicalNode::Scan(scan) = &plan.node else {
        return Err(PgError::internal("expected scan node"));
    };
    assert_eq!(scan.quals, vec![join_cond, base_cond, base_filter, join_filter]);
    Ok(())
}

#[test]
fn skip_unselective_bitmap_only_when_forward_index_has_useful_pathkeys() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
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
    let col_a_1 = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let col_a_2 = BoundExpr::column(0, 2, 1, TypeId::INT4);
    let eq = super::super::equivclass::operation(&env, 96, 0, col_a_1.clone(), col_a_2)
        .ok_or_else(|| PgError::internal("missing int4eq"))?;
    let scan = LogicalScan {
        rt_index: 1,
        source: ScanSource::OneRow,
        quals: Vec::new(),
        policies: Vec::new(),
        with_rowid: false,
        system: Vec::new(),
        reads: None,
    };
    let lp = Rc::new(LogicalPlan {
        node: LogicalNode::Scan(Box::new(scan.clone())),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    });
    let mk_root = |with_ec: bool| -> Result<(PlannerInfo, RelId)> {
        let mut p = Problem {
            level: 0,
            entries: vec![None, None, None],
            nulls: super::super::relids::NullSets::new(),
            base: Relids::one(1).with(2),
            outer: Relids::EMPTY,
            specials: Vec::new(),
            fixed: Relids::EMPTY,
            clauses: Vec::new(),
            domains: vec![Relids::one(1).with(2)],
            classes: Default::default(),
            ops: Default::default(),
            computed: Vec::new(),
            join_scopes: Vec::new(),
            seen: Default::default(),
            needed: Default::default(),
            needed_order: Vec::new(),
            security: 0,
            last_serial: 0,
            waiting: [Vec::new(), Vec::new(), Vec::new()],
            limits: (8, 8),
            shares: None,
            view: None,
        };
        if with_ec {
            let c = p.condition(&st, eq.clone(), Relids::one(1).with(2));
            assert!(p.equate(&st, c, 0)?.is_none());
        }
        let mut root = PlannerInfo::new(p, Rc::clone(&lp), &crate::paths::Goal::default());
        let mut r = RelOptInfo::new(RelOptKind::Base, Relids::one(1), 10.0, 4.0);
        r.has_eclass_joins = with_ec;
        let rel = root.add_rel(r);
        Ok((root, rel))
    };
    let key = SortKeySpec { expr: col_a_1, descending: false, nulls_first: false, collation: 0, using_op: None };
    let choices = vec![
        Choice {
            pick: Pick::Index(100, ScanDirection::Forward),
            disabled: 0,
            cost: Cost::default(),
            order: vec![key],
            by: Vec::new(),
            narrows: true,
            shared: None,
        },
        Choice {
            pick: Pick::Bitmap,
            disabled: 0,
            cost: Cost::default(),
            order: Vec::new(),
            by: Vec::new(),
            narrows: true,
            shared: None,
        },
    ];
    let (mut root_ec, rel_ec) = mk_root(true)?;
    assert!(root_ec.skip_unselective_bitmap(&st, rel_ec, &scan, &choices)?);
    let (mut root_no_ec, rel_no_ec) = mk_root(false)?;
    assert!(!root_no_ec.skip_unselective_bitmap(&st, rel_no_ec, &scan, &choices)?);
    Ok(())
}
