use super::*;
use crate::context::{PlanContext, PlanOptions};
use crate::logical::{LogicalNode, LogicalPlan};
use crate::optimizer::initsplan::{Clause, Problem};
use pgarbor_sql::ir::{OpExpr, OpRef};
use pgarbor_types::TypeId;

#[test]
fn get_memoize_path_tightens_rescan_using_nullable_base_rel_rows() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions { enable_memoize: true, ..PlanOptions::default() },
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let st = PlannerState::new(&ctx);
    let lp = Rc::new(LogicalPlan {
        node: LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
            rt_index: 0,
            source: crate::logical::ScanSource::OneRow,
            quals: Vec::new(),
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![1, 2],
        level: 0,
    });
    let mut p = super::super::initsplan::Problem {
        level: 0,
        entries: vec![
            None,
            Some(super::super::initsplan::Entry {
                plan: lp.as_ref().clone(),
                rows: 2.0,
                inherits: false,
                node: None,
                others: Vec::new(),
                partial: Vec::new(),
                quals: Vec::new(),
                joins: Vec::new(),
                reads_directly: Relids::EMPTY,
                reads_all: Relids::EMPTY,
                reads: Vec::new(),
                read_by: Relids::EMPTY,
                nulled_by: Relids::one(3),
            }),
            Some(super::super::initsplan::Entry {
                plan: lp.as_ref().clone(),
                rows: 1.0,
                inherits: false,
                node: None,
                others: Vec::new(),
                partial: Vec::new(),
                quals: Vec::new(),
                joins: Vec::new(),
                reads_directly: Relids::one(1),
                reads_all: Relids::one(1),
                reads: Vec::new(),
                read_by: Relids::EMPTY,
                nulled_by: Relids::EMPTY,
            }),
        ],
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
    // Simulate `tt4.f1` nulled by outer join relid 3, so `self.p.relids(expr)` is {1, 3}.
    let nulled_rt = p.nulls.index(1, Relids::one(3));
    let nulled_col = BoundExpr::column(0, nulled_rt, 1, TypeId::TEXT);
    if let Some(Some(entry2)) = p.entries.get_mut(2) {
        entry2.reads.push(nulled_col.clone());
    }
    assert_eq!(p.relids(&nulled_col), Relids::one(1).with(3));
    let mut info = PlannerInfo::new(p, lp, &crate::paths::Goal::default());
    let r1 = info.add_rel(super::super::pathnodes::RelOptInfo::new(
        super::super::pathnodes::RelOptKind::Base,
        Relids::one(1),
        1.0,
        11.0,
    ));
    info.join_rel_hash.insert(Relids::one(1), r1);
    let r2 = info.add_rel(super::super::pathnodes::RelOptInfo::new(
        super::super::pathnodes::RelOptKind::Base,
        Relids::one(2),
        1.0,
        32.0,
    ));
    info.join_rel_hash.insert(Relids::one(2), r2);
    let outer_rel = info.add_rel(super::super::pathnodes::RelOptInfo::new(
        super::super::pathnodes::RelOptKind::Join,
        Relids::one(1).with(3),
        2.0,
        11.0,
    ));
    let outer_path = info.blank_path(outer_rel, super::super::pathnodes::PathNode::Dummy);
    let mut inner_path = info.blank_path(r2, super::super::pathnodes::PathNode::Dummy);
    inner_path.cost = Cost { startup: 0.0, total: 0.52 };
    inner_path.rescan = Cost { startup: 0.0, total: 0.52 };
    let inner_path = Rc::new(inner_path);
    let sj = super::super::joinrels::init_dummy_sjinfo(Relids::one(1), Relids::one(2));
    let extra = JoinPathExtraData {
        restrictlist: &[],
        mergeclause_list: Vec::new(),
        inner_unique: false,
        sjinfo: &sj,
        special: None,
        semifactors: None,
        param_source_rels: Relids::EMPTY,
    };
    let mpath = info
        .get_memoize_path(&st, JoinRelPair { joinrel: 0, outerrel: outer_rel, innerrel: r2, jointype: JoinType::Inner }, &inner_path, &outer_path, &extra)?
        .expect("expected Memoize path");
    assert!(mpath.rescan.total < inner_path.cost.total, "expected rel_cap to lower rescan cost: {:?}", mpath.rescan);
    Ok(())
}

#[test]
fn get_memoize_path_does_not_tighten_large_unanalyzed_rel_when_guess_true() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions { enable_memoize: true, ..PlanOptions::default() },
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let st = PlannerState::new(&ctx);
    let lp = Rc::new(LogicalPlan {
        node: LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
            rt_index: 0,
            source: crate::logical::ScanSource::OneRow,
            quals: Vec::new(),
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![1, 2],
        level: 0,
    });
    let col = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let p = super::super::initsplan::Problem {
        level: 0,
        entries: vec![
            None,
            Some(super::super::initsplan::Entry {
                plan: lp.as_ref().clone(),
                rows: 2550.0,
                inherits: false,
                node: None,
                others: Vec::new(),
                partial: Vec::new(),
                quals: Vec::new(),
                joins: Vec::new(),
                reads_directly: Relids::EMPTY,
                reads_all: Relids::EMPTY,
                reads: Vec::new(),
                read_by: Relids::EMPTY,
                nulled_by: Relids::EMPTY,
            }),
            Some(super::super::initsplan::Entry {
                plan: lp.as_ref().clone(),
                rows: 1.0,
                inherits: false,
                node: None,
                others: Vec::new(),
                partial: Vec::new(),
                quals: Vec::new(),
                joins: Vec::new(),
                reads_directly: Relids::one(1),
                reads_all: Relids::one(1),
                reads: vec![col],
                read_by: Relids::EMPTY,
                nulled_by: Relids::EMPTY,
            }),
        ],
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
    let mut info = PlannerInfo::new(p, lp, &crate::paths::Goal::default());
    let mut rel1 = super::super::pathnodes::RelOptInfo::new(
        super::super::pathnodes::RelOptKind::Base,
        Relids::one(1),
        2550.0,
        4.0,
    );
    rel1.tuples = 2550.0;
    let r1 = info.add_rel(rel1);
    info.join_rel_hash.insert(Relids::one(1), r1);
    let r2 = info.add_rel(super::super::pathnodes::RelOptInfo::new(
        super::super::pathnodes::RelOptKind::Base,
        Relids::one(2),
        1.0,
        4.0,
    ));
    info.join_rel_hash.insert(Relids::one(2), r2);
    let outer_rel = info.add_rel(super::super::pathnodes::RelOptInfo::new(
        super::super::pathnodes::RelOptKind::Join,
        Relids::one(1),
        10000.0,
        4.0,
    ));
    let outer_path = info.blank_path(outer_rel, super::super::pathnodes::PathNode::Dummy);
    let mut inner_path = info.blank_path(r2, super::super::pathnodes::PathNode::Dummy);
    inner_path.cost = Cost { startup: 0.0, total: 0.52 };
    inner_path.rescan = Cost { startup: 0.0, total: 0.52 };
    let inner_path = Rc::new(inner_path);
    let sj = super::super::joinrels::init_dummy_sjinfo(Relids::one(1), Relids::one(2));
    let extra = JoinPathExtraData {
        restrictlist: &[],
        mergeclause_list: Vec::new(),
        inner_unique: false,
        sjinfo: &sj,
        special: None,
        semifactors: None,
        param_source_rels: Relids::EMPTY,
    };
    let mpath = info
        .get_memoize_path(&st, JoinRelPair { joinrel: 0, outerrel: outer_rel, innerrel: r2, jointype: JoinType::Inner }, &inner_path, &outer_path, &extra)?
        .expect("expected Memoize path");
    assert!(
        mpath.rescan.total >= inner_path.cost.total,
        "large unanalyzed rel with guess=true must not lower rescan cost: {:?}",
        mpath.rescan
    );
    Ok(())
}

#[test]
fn recorded_distinct_rounds_negative_stadistinct_and_caps_computed_subplan() -> Result<()> {
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec, IndexKeySpec, IndexSpec};
    use pgarbor_catalog::model::relation::Persistence;
    use pgarbor_catalog::model::stats::{ColumnStats, RelationStats};
    use pgarbor_catalog::model::IndexMethod;
    use pgarbor_catalog::RelKind;
    use pgarbor_common::PgError;

    let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let spec = CreateTableSpec {
        namespace: 2200,
        name: "sj_test".to_string(),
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
    let mut tbl = None;
    let (_r, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
        tbl = t.create_table(&spec)?.map(|c| c.table);
        Ok(())
    })?;
    let tbl = tbl.ok_or_else(|| PgError::internal("sj_test not created"))?;
    let ispec = IndexSpec {
        user_am: 0,
        table: tbl,
        name: Some("sj_test_a_key".to_string()),
        unique: true,
        nulls_not_distinct: false,
        method: IndexMethod::Btree,
        keys: vec![IndexKeySpec {
            column: Some("a".to_string()),
            expr: None,
            expr_func_name: None,
            expr_type: None,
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
        tablespace: None,
        if_not_exists: false,
        concurrently: false,
        only: false,
    };
    let (_r, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| t.create_index(&ispec).map(|_| ()))?;
    let mut stats = RelationStats::new(tbl);
    stats.pages = 1;
    stats.tuples = 3.0;
    stats.put_column(ColumnStats {
        attnum: 1,
        inherited: false,
        null_frac: 1.0 / 3.0,
        width: 4,
        distinct: -0.666_666_7_f32,
        slots: Vec::new(),
    });
    stats.put_column(ColumnStats {
        attnum: 2,
        inherited: false,
        null_frac: 1.0 / 3.0,
        width: 4,
        distinct: -0.666_666_7_f32,
        slots: Vec::new(),
    });
    let (_r, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| t.update_stats(tbl, |s| *s = stats))?;

    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions { enable_memoize: true, ..PlanOptions::default() },
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let st = PlannerState::new(&ctx);
    let make_plan = |rt: u32| LogicalPlan {
        node: LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
            rt_index: rt,
            source: crate::logical::ScanSource::Table {
                table: crate::plan::TableRef {
                    check_as: None,
                    select_cols: Vec::new(),
                    select_acl: None,
                    oid: tbl,
                    schema: "public".into(),
                    name: "sj_test".into(),
                    alias: "sj_test".into(),
                    ncols: 2,
                    col_types: vec![TypeId::INT4, TypeId::INT4],
                },
                is_virtual: false,
            },
            quals: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            policies: Vec::new(),
            reads: None,
        })),
        rels: vec![rt],
        out: Vec::new(),
        vars: Vec::new(),
        level: 0,
    };
    let lp = Rc::new(make_plan(1));
    let e1 = super::super::initsplan::Entry {
        plan: make_plan(1),
        rows: 3.0,
        inherits: false,
        node: None,
        others: Vec::new(),
        partial: Vec::new(),
        quals: Vec::new(),
        joins: Vec::new(),
        reads_directly: Relids::EMPTY,
        reads_all: Relids::EMPTY,
        reads: Vec::new(),
        read_by: Relids::EMPTY,
        nulled_by: Relids::EMPTY,
    };
    let e2 = super::super::initsplan::Entry {
        plan: make_plan(2),
        rows: 1.0,
        inherits: false,
        node: None,
        others: Vec::new(),
        partial: Vec::new(),
        quals: Vec::new(),
        joins: Vec::new(),
        reads_directly: Relids::one(1),
        reads_all: Relids::one(1),
        reads: vec![BoundExpr::column(0, 1, 2, TypeId::INT4)],
        read_by: Relids::EMPTY,
        nulled_by: Relids::EMPTY,
    };
    let eq_a = BoundExpr::new(
        ExprKind::Op(Box::new(OpExpr {
            op: OpRef { op: 96, proc: 65, name: "=".into(), volatility: pgarbor_types::catalog_data::Volatility::Immutable, strict: true, collation: 0 },
            args: vec![BoundExpr::column(0, 1, 1, TypeId::INT4), BoundExpr::column(0, 2, 1, TypeId::INT4)],
        })),
        TypeId::BOOL,
    );
    let c0 = Clause {
        expr: eq_a,
        relids: Relids::one(1).with(2),
        required: Relids::one(1).with(2),
        incompatible: Relids::EMPTY,
        outer: Relids::EMPTY,
        filters: false,
        has_clone: false,
        is_clone: false,
        constant: false,
        security: 0,
        left: Relids::one(1),
        right: Relids::one(2),
        joins: true,
        families: Rc::new(Vec::new()),
        hashes: true,
        left_class: None,
        right_class: None,
        made_for: None,
        serial: 1,
        selectivity: None,
    };
    let p = Problem {
        level: 0,
        entries: vec![None, Some(e1), Some(e2)],
        nulls: super::super::relids::NullSets::new(),
        base: Relids::one(1).with(2),
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: vec![c0],
        domains: Vec::new(),
        classes: Default::default(),
        ops: Default::default(),
        computed: Vec::new(),
        join_scopes: Vec::new(),
        seen: Default::default(),
        needed: Default::default(),
        needed_order: Vec::new(),
        security: 0,
        last_serial: 1,
        waiting: [Vec::new(), Vec::new(), Vec::new()],
        limits: (0, 0),
        shares: None,
        view: None,
    };
    let mut info = PlannerInfo::new(p, lp, &crate::paths::Goal::default());
    let r1 = info.add_rel(super::super::pathnodes::RelOptInfo::new(
        super::super::pathnodes::RelOptKind::Base,
        Relids::one(1),
        3.0,
        8.0,
    ));
    info.join_rel_hash.insert(Relids::one(1), r1);
    let r2 = info.add_rel(super::super::pathnodes::RelOptInfo::new(
        super::super::pathnodes::RelOptKind::Base,
        Relids::one(2),
        1.0,
        8.0,
    ));
    info.join_rel_hash.insert(Relids::one(2), r2);
    let outer_path = info.blank_path(r1, super::super::pathnodes::PathNode::Dummy);
    let mut inner_path = info.blank_path(r2, super::super::pathnodes::PathNode::Dummy);
    inner_path.ppi_clauses = vec![0];
    inner_path.required_outer = Relids::one(1);
    inner_path.cost = Cost { startup: 0.0, total: 4.01 };
    inner_path.rescan = Cost { startup: 0.0, total: 4.01 };
    let inner_path = Rc::new(inner_path);
    let sj = super::super::joinrels::init_dummy_sjinfo(Relids::one(1), Relids::one(2));
    let extra = JoinPathExtraData {
        restrictlist: &[0],
        mergeclause_list: Vec::new(),
        inner_unique: false,
        sjinfo: &sj,
        special: None,
        semifactors: None,
        param_source_rels: Relids::EMPTY,
    };
    let mpath = info
        .get_memoize_path(&st, JoinRelPair { joinrel: 0, outerrel: r1, innerrel: r2, jointype: JoinType::Inner }, &inner_path, &outer_path, &extra)?
        .expect("expected Memoize path");
    // `-(-0.6666667_f32 as f64) * 3.0 = 2.0000000596...` must round to `2.0`, yielding a cache hit
    // and lowering `rescan` strictly below `4.01` (matching PG 18.7 `join.out` 8173).
    assert!(
        mpath.rescan.total < inner_path.cost.total,
        "expected rounded ndistinct=2 to beat uncached 4.01, got {:?}",
        mpath.rescan
    );
    Ok(())
}
