use super::*;
use crate::context::{PlanContext, PlanOptions};
use crate::optimizer::initsplan::Problem;
use crate::optimizer::pathnodes::{PathNode, ScanPath, Scanned};
use crate::paths::Goal;
use crate::scan_cost::Cost;
use crate::index::Pick;
use crate::logical::LogicalPlan;
use pgarbor_sql::ir::BoundExpr;

fn test_root(env: &pgarbor_catalog::env::CatalogEnv, opts: PlanOptions) -> (PlannerInfo, Rc<LogicalPlan>) {
    let lp = Rc::new(LogicalPlan {
        node: LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
            rt_index: 0,
            source: ScanSource::OneRow,
            quals: Vec::new(),
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: Vec::new(),
        level: 0,
    });
    let p = Problem {
        level: 0,
        entries: Vec::new(),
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
    let mut root = PlannerInfo::new(p, Rc::clone(&lp), &Goal::default());
    root.parallel_mode_ok = true;
    let _ = (env, opts);
    (root, lp)
}

#[test]
fn mixed_partial_and_nonpartial_append_builds_parallel_append() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let mut opts = PlanOptions::default();
    opts.parallel.workers_per_gather = 4;
    opts.parallel.setup_cost = 0.0;
    opts.parallel.tuple_cost = 0.0;
    opts.parallel.min_table_scan_pages = 0.0;
    opts.parallel.append = true;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: opts.clone(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let st = PlannerState::new(&ctx);
    let (mut root, lp) = test_root(&env, opts);
    let mut parent = RelOptInfo::new(RelOptKind::Base, Relids::one(1), 50.0, 20.0);
    parent.consider_parallel = true;
    let parent_id = root.add_rel(parent);
    let mut children = Vec::new();
    // Mirror a_star..f_star where c_star and d_star have parallel_workers = 0.
    for (idx, (rows, workers)) in [(3.0, Some(1)), (4.0, Some(1)), (4.0, None), (16.0, None), (7.0, Some(1)), (16.0, Some(1))].into_iter().enumerate() {
        let mut child = RelOptInfo::new(RelOptKind::OtherMember, Relids::one(1), rows, 20.0);
        child.consider_parallel = true;
        child.rel_parallel_workers = Some(workers.unwrap_or(0));
        let cid = root.add_rel(child);
        let seq_cost = Cost { startup: 0.0, total: 1.0 + rows * 0.01 };
        let seq = Path {
            rows,
            cost: seq_cost,
            rescan: seq_cost,
            parallel_safe: true,
            parallel_workers: 0,
            parallel_aware: false,
            ..root.blank_path(cid, PathNode::Scan(ScanPath { of: Scanned::Table(Rc::clone(&lp)), names: Rc::new(Vec::new()), loops: None, pick: Pick::Seq, searches: false }))
        };
        add_path(&mut root.rels[cid], seq);
        if let Some(w) = workers {
            let p_cost = Cost { startup: 0.0, total: 1.0 + rows * 0.01 / 1.7 };
            let pseq = Path {
                rows: rows / 1.7,
                cost: p_cost,
                rescan: p_cost,
                parallel_safe: true,
                parallel_workers: w,
                parallel_aware: true,
                ..root.blank_path(cid, PathNode::Scan(ScanPath { of: Scanned::Table(Rc::clone(&lp)), names: Rc::new(Vec::new()), loops: None, pick: Pick::Seq, searches: false }))
            };
            add_partial_path(&mut root.rels[cid], pseq);
        }
        set_cheapest(&mut root.rels[cid]);
        children.push(cid);
        let _ = (idx, BoundExpr::bool_const(true));
    }
    root.add_paths_to_append_rel(&st, parent_id, &children)?;
    assert_eq!(root.rels[parent_id].partial_pathlist.len(), 1);
    let pa = &root.rels[parent_id].partial_pathlist[0];
    assert!(pa.parallel_aware);
    assert_eq!(pa.parallel_workers, 3);
    let PathNode::Append(ap) = &pa.node else { panic!("expected Append") };
    assert_eq!(ap.first_partial_path, 2);
    assert_eq!(ap.subpaths.len(), 6);
    let serial = root.rels[parent_id].pathlist.first().unwrap();
    assert!(pa.cost.total < serial.cost.total, "pa={} serial={}", pa.cost.total, serial.cost.total);
    Ok(())
}

#[test]
fn set_planned_pathlist_disables_parallel_safe_when_lateral() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let opts = PlanOptions::default();
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: opts.clone(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    let (mut root, lp) = test_root(&env, opts);
    let node = crate::plan::PlanNode::new(
        crate::plan::NodeKind::Result(crate::plan::ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
        Vec::new(),
    );
    root.p.entries.push(None);
    root.p.entries.push(Some(super::super::initsplan::Entry {
        plan: (*lp).clone(),
        quals: Vec::new(),
        joins: Vec::new(),
        nulled_by: Relids::EMPTY,
        reads: Vec::new(),
        reads_directly: Relids::EMPTY,
        reads_all: Relids::EMPTY,
        read_by: Relids::EMPTY,
        rows: 1.0,
        node: Some(node),
        others: Vec::new(),
        partial: Vec::new(),
        inherits: false,
    }));
    // Non-lateral planned node remains parallel-safe.
    let mut non_lat = RelOptInfo::new(RelOptKind::Base, Relids::one(1), 1.0, 4.0);
    non_lat.consider_parallel = true;
    let non_lat_id = root.add_rel(non_lat);
    root.set_planned_pathlist(&mut st, non_lat_id, 1)?;
    assert_eq!(root.rels[non_lat_id].pathlist.len(), 1);
    assert!(root.rels[non_lat_id].pathlist[0].parallel_safe);

    // Lateral planned node depends on outer PARAM_EXEC values and must not be marked parallel-safe.
    let mut lat = RelOptInfo::new(RelOptKind::Base, Relids::one(1), 1.0, 4.0);
    lat.consider_parallel = true;
    lat.lateral_relids = Relids::one(2);
    let lat_id = root.add_rel(lat);
    root.set_planned_pathlist(&mut st, lat_id, 1)?;
    assert_eq!(root.rels[lat_id].pathlist.len(), 1);
    assert!(!root.rels[lat_id].pathlist[0].parallel_safe);
    Ok(())
}

#[test]
fn warm_pre_pathlist_ec_clauses_orders_self_join_and_partial_index() -> Result<()> {
    use crate::logical::LogicalScan;
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec, IndexKeySpec, IndexSpec};
    use pgarbor_catalog::model::index::IndexMethod;
    use pgarbor_catalog::model::relation::{Persistence, RelKind};
    use pgarbor_catalog::model::StoredExpr;
    use pgarbor_catalog::testing;
    use pgarbor_common::Oid;
    use pgarbor_types::TypeId;

    let (mut kv, env) = testing::bootstrapped()?;
    let mk_tbl = |name: &str, cols: &[&str]| CreateTableSpec {
        namespace: 2200,
        name: name.to_string(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: cols.iter().map(|c| ColumnSpec::new(*c, TypeId::INT4)).collect(),
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let (mut sj_oid, mut pj_oid, mut pj_other_oid) = (0, 0, 0);
    let (_, env) = testing::run(&mut kv, &env, |t| {
        sj_oid = t.create_table(&mk_tbl("sj_warm", &["a", "b"]))?.expect("sj").table;
        pj_oid = t.create_table(&mk_tbl("pj_warm", &["id"]))?.expect("pj").table;
        pj_other_oid = t.create_table(&mk_tbl("pj_other", &["id"]))?.expect("pj_other").table;
        t.create_index(&IndexSpec {
            table: pj_oid,
            name: Some("pj_warm_id_idx".to_string()),
            method: IndexMethod::Btree,
            user_am: 0,
            unique: true,
            keys: vec![IndexKeySpec {
                column: Some("id".to_string()),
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
            predicate: Some(StoredExpr::new("(id IS NOT NULL)")),
            options: Vec::new(),
            nulls_not_distinct: false,
            if_not_exists: false,
            concurrently: false,
            only: false,
            tablespace: None,
        })?;
        Ok(())
    })?;
    let mk_entry = |rt: u32, oid: Oid, name: &str, ncols: u32| {
        let table = crate::plan::TableRef {
            oid,
            schema: "public".to_string(),
            name: name.to_string(),
            alias: name.to_string(),
            ncols,
            col_types: vec![TypeId::INT4; ncols as usize],
            check_as: None,
            select_cols: Vec::new(),
            select_acl: None,
        };
        let plan = LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: rt,
                source: ScanSource::Table { table, is_virtual: false },
                quals: Vec::new(),
                policies: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                reads: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![rt],
            level: 0,
        };
        Some(super::super::initsplan::Entry {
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
    let mut opts = PlanOptions::default();
    opts.enable_self_join_elimination = true;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: opts.clone(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let st = PlannerState::new(&ctx);
    let (mut root, _) = test_root(&env, opts);
    let base = Relids::one(1).with(2).with(3).with(4);
    root.p.base = base;
    root.p.domains = vec![base];
    root.p.entries = vec![
        None,
        mk_entry(1, sj_oid, "sj_warm", 2),
        mk_entry(2, sj_oid, "sj_warm", 2),
        mk_entry(3, pj_oid, "pj_warm", 1),
        mk_entry(4, pj_other_oid, "pj_other", 1),
    ];
    let col = |rt: u32, att: i16| BoundExpr::column(0, rt, att, TypeId::INT4);
    let eq = |l: BoundExpr, r: BoundExpr| -> Result<BoundExpr> {
        super::super::equivclass::operation(&env, 96, 0, l, r)
            .ok_or_else(|| pgarbor_common::PgError::internal("missing int4 ="))
    };
    // Seed reversed source equalities: (a2.a = b1.b) and (pj.id = pj_other.id).
    let c_sj = root.p.condition(&st, eq(col(2, 1), col(1, 2))?, Relids::one(1).with(2));
    let c_pj = root.p.condition(&st, eq(col(3, 1), col(4, 1))?, Relids::one(3).with(4));
    assert!(root.p.equate(&st, c_sj, 0)?.is_none());
    assert!(root.p.equate(&st, c_pj, 0)?.is_none());
    let initial_len = root.p.clauses.len();

    root.warm_pre_pathlist_ec_clauses(&st);
    let derived: Vec<_> = root.p.clauses[initial_len..].iter().filter_map(|c| c.operands()).collect();
    assert_eq!(derived.len(), 2, "derived={derived:?}");
    assert!(derived.contains(&(&col(1, 2), &col(2, 1))), "expected (b1.b = a2.a), got {derived:?}");
    assert!(derived.contains(&(&col(4, 1), &col(3, 1))), "expected (pj_other.id = pj.id), got {derived:?}");

    // When the same-table pair sits on opposite sides of an outer join, it is skipped.
    let (mut oj_root, _) = test_root(&env, PlanOptions { enable_self_join_elimination: true, ..PlanOptions::default() });
    oj_root.p.base = Relids::one(1).with(2);
    oj_root.p.domains = vec![Relids::one(1).with(2)];
    oj_root.p.entries = vec![None, mk_entry(1, sj_oid, "sj_warm", 2), mk_entry(2, sj_oid, "sj_warm", 2)];
    oj_root.p.specials.push(super::super::initsplan::Special {
        kind: super::super::initsplan::Kind::Left,
        id: 5,
        min_left: Relids::one(1),
        read_left: Relids::one(1),
        min_right: Relids::one(2),
        left: Relids::one(1),
        right: Relids::one(2),
        above_left: Relids::EMPTY,
        above_right: Relids::EMPTY,
        below_left: Relids::EMPTY,
        below_right: Relids::EMPTY,
        strict: true,
        unique: None,
    });
    let c_oj = oj_root.p.condition(&st, eq(col(2, 1), col(1, 2))?, Relids::one(1).with(2));
    assert!(oj_root.p.equate(&st, c_oj, 0)?.is_none());
    let oj_initial = oj_root.p.clauses.len();
    oj_root.warm_pre_pathlist_ec_clauses(&st);
    assert_eq!(oj_root.p.clauses.len(), oj_initial);
    Ok(())
}
