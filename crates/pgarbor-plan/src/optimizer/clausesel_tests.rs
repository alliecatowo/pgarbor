use super::*;
use std::sync::Arc;
use crate::context::{PlanContext, PlanOptions};
use crate::logical::{LogicalNode, LogicalPlan, LogicalScan};
use crate::optimizer::initsplan::Entry;
use crate::plan::TableRef;
use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableExtra, CreateTableSpec, PartitionKeyItemSpec, PartitionKeySpec};
use pgarbor_catalog::model::relation::{Persistence, RelKind};
use pgarbor_catalog::model::stats::{ColumnStats, RelationStats, StatSlot, KIND_HISTOGRAM};
use pgarbor_catalog::model::CatalogObject;
use pgarbor_catalog::persist;
use pgarbor_catalog::snapshot::CatalogSnapshot;
use pgarbor_catalog::testing;
use pgarbor_sql::ir::{OpExpr, OpRef};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{Datum, TypeId};

#[test]
fn share_of_entry_falls_back_to_partitioned_tree_stats() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let mut parent_oid = 0;
    let spec = CreateTableSpec {
        namespace: 2200,
        name: "pt_sel".to_string(),
        owner: 10,
        kind: RelKind::PartitionedTable,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("x", TypeId::INT4)],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: CreateTableExtra {
            partition_key: Some(PartitionKeySpec { strategy: b'r', items: vec![PartitionKeyItemSpec::column("x".to_string())] }),
            ..Default::default()
        },
    };
    let (_, _) = testing::run(&mut kv, &env, |t| {
        if let Some(created) = t.create_table(&spec)? {
            parent_oid = created.table;
        }
        Ok(())
    })?;
    // Store inherited column histogram spanning [0, 100] so `x > 20` is ~0.8 (not default 1/3).
    let stats = RelationStats {
        relation: parent_oid,
        pages: 0,
        tuples: 1000.0,
        columns: vec![ColumnStats {
            attnum: 1,
            inherited: true,
            null_frac: 0.0,
            width: 4,
            distinct: 100.0,
            slots: vec![StatSlot {
                kind: KIND_HISTOGRAM,
                op: 97, // int4lt
                collation: 0,
                numbers: Vec::new(),
                value_type: 0,
                values: vec![Datum::Int4(0), Datum::Int4(50), Datum::Int4(100)],
            }],
        }],
        ..RelationStats::default()
    };
    persist::put_object_version(&mut kv, &CatalogObject::Stats(Arc::new(stats)), None)?;
    let env = env.with_snapshot(CatalogSnapshot::load(&kv)?);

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
    let scan = LogicalScan {
        rt_index: 1,
        source: ScanSource::Table {
            table: TableRef {
                oid: parent_oid,
                schema: "public".into(),
                name: "pt_sel".into(),
                alias: "pt_sel".into(),
                ncols: 1,
                col_types: vec![TypeId::INT4],
                check_as: None,
                select_cols: Vec::new(),
                select_acl: None,
            },
            is_virtual: false,
        },
        quals: Vec::new(),
        with_rowid: false,
        system: Vec::new(),
        policies: Vec::new(),
        reads: None,
    };
    let plan = LogicalPlan {
        node: LogicalNode::Scan(Box::new(scan)),
        vars: vec![BoundExpr::column(0, 1, 1, TypeId::INT4)],
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    };
    let entry = Entry {
        plan,
        quals: Vec::new(),
        joins: Vec::new(),
        nulled_by: Relids::EMPTY,
        reads: Vec::new(),
        reads_directly: Relids::EMPTY,
        reads_all: Relids::EMPTY,
        read_by: Relids::EMPTY,
        rows: 1000.0,
        node: None,
        others: Vec::new(),
        partial: Vec::new(),
        inherits: true,
    };
    let problem = Problem {
        level: 0,
        entries: vec![None, Some(entry)],
        nulls: NullSets::new(),
        base: Relids::EMPTY.with(1),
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
    let qual = BoundExpr::new(
        ExprKind::Op(Box::new(OpExpr {
            op: OpRef { op: 521, proc: 147, name: ">".into(), volatility: Volatility::Immutable, strict: true, collation: 0 },
            args: vec![BoundExpr::column(0, 1, 1, TypeId::INT4), BoundExpr::constant(Datum::Int4(20), TypeId::INT4)],
        })),
        TypeId::BOOL,
    );
    let sel = problem.share_of_entry(&st, 1, &[qual])?;
    assert!(sel > 0.7 && sel < 0.9, "expected histogram selectivity ~0.8, got {sel}");
    Ok(())
}

#[test]
fn fk_join_selectivity_accounts_for_composite_fk_and_const_ec() -> Result<()> {
    use pgarbor_catalog::ddl::spec::{ConstraintSpec, ConstraintSpecKind};
    use pgarbor_catalog::model::{FkAction, FkMatch};
    use pgarbor_catalog::model::stats::{ColumnStats, RelationStats};

    let (mut kv, env) = testing::bootstrapped()?;
    let mut tbl_oid = 0;
    let spec = CreateTableSpec {
        namespace: 2200,
        name: "fkest".to_string(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![
            ColumnSpec::new("x", TypeId::INT4),
            ColumnSpec::new("x10", TypeId::INT4),
            ColumnSpec::new("x10b", TypeId::INT4),
            ColumnSpec::new("x100", TypeId::INT4),
        ],
        constraints: vec![ConstraintSpec {
            name: Some("fkest_pk".to_string()),
            kind: ConstraintSpecKind::Unique {
                columns: vec!["x".into(), "x10".into(), "x100".into()],
                include: Vec::new(),
                nulls_not_distinct: false,
            },
            deferrable: false,
            initially_deferred: false,
            period: false,
            not_valid: false,
            enforced: true,
            index_options: Vec::new(),
            index_tablespace: None,
            child_checks: Vec::new(),
            position: None,
            check_system_vars: false,
        }],
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let (_, env) = testing::run(&mut kv, &env, |t| {
        if let Some(created) = t.create_table(&spec)? {
            tbl_oid = created.table;
        }
        Ok(())
    })?;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.add_constraint(
            tbl_oid,
            &ConstraintSpec {
                name: Some("fk".to_string()),
                kind: ConstraintSpecKind::ForeignKey {
                    columns: vec!["x".into(), "x10b".into(), "x100".into()],
                    ref_table: tbl_oid,
                    ref_columns: vec!["x".into(), "x10".into(), "x100".into()],
                    on_update: FkAction::NoAction,
                    on_delete: FkAction::NoAction,
                    match_type: FkMatch::Simple,
                    delete_set_columns: Vec::new(),
                },
                deferrable: false,
                initially_deferred: false,
                period: false,
                not_valid: false,
                enforced: true,
                index_options: Vec::new(),
                index_tablespace: None,
                child_checks: Vec::new(),
                position: None,
                check_system_vars: false,
            },
        )?;
        Ok(())
    })?;
    let stats = RelationStats {
        relation: tbl_oid,
        pages: 10,
        tuples: 1000.0,
        columns: vec![
            ColumnStats { attnum: 1, inherited: false, null_frac: 0.0, width: 4, distinct: 1000.0, slots: Vec::new() },
            ColumnStats { attnum: 2, inherited: false, null_frac: 0.0, width: 4, distinct: 100.0, slots: Vec::new() },
            ColumnStats { attnum: 3, inherited: false, null_frac: 0.0, width: 4, distinct: 100.0, slots: Vec::new() },
            ColumnStats { attnum: 4, inherited: false, null_frac: 0.0, width: 4, distinct: 10.0, slots: Vec::new() },
        ],
        ..RelationStats::default()
    };
    persist::put_object_version(&mut kv, &CatalogObject::Stats(Arc::new(stats)), None)?;
    let env = env.with_snapshot(CatalogSnapshot::load(&kv)?);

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
    let mk_scan = |rt: u32, alias: &str, quals: Vec<BoundExpr>| LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: rt,
            source: ScanSource::Table {
                table: TableRef {
                    oid: tbl_oid,
                    schema: "public".into(),
                    name: "fkest".into(),
                    alias: alias.into(),
                    ncols: 4,
                    col_types: vec![TypeId::INT4; 4],
                    check_as: None,
                    select_cols: Vec::new(),
                    select_acl: None,
                },
                is_virtual: false,
            },
            quals,
            with_rowid: false,
            system: Vec::new(),
            policies: Vec::new(),
            reads: None,
        })),
        vars: (1..=4).map(|a| BoundExpr::column(0, rt, a, TypeId::INT4)).collect(),
        out: Vec::new(),
        rels: vec![rt],
        level: 0,
    };
    let eq = |l: BoundExpr, r: BoundExpr| -> BoundExpr {
        let op = crate::index::op_ref(&env, 96, 0).expect("int4eq");
        BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args: vec![l, r] })), TypeId::BOOL)
    };
    let f1 = mk_scan(1, "f1", vec![eq(BoundExpr::column(0, 1, 4, TypeId::INT4), BoundExpr::constant(Datum::Int4(2), TypeId::INT4))]);
    let f2 = mk_scan(2, "f2", Vec::new());
    let lp = LogicalPlan {
        node: LogicalNode::Join(Box::new(crate::logical::LogicalJoin {
            join_type: crate::plan::JoinType::Inner,
            left: f1,
            right: f2,
            quals: vec![
                eq(BoundExpr::column(0, 1, 1, TypeId::INT4), BoundExpr::column(0, 2, 1, TypeId::INT4)),
                eq(BoundExpr::column(0, 1, 2, TypeId::INT4), BoundExpr::column(0, 2, 3, TypeId::INT4)),
                eq(BoundExpr::column(0, 1, 4, TypeId::INT4), BoundExpr::column(0, 2, 4, TypeId::INT4)),
            ],
            lateral: false,
            above: None,
            from_list: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![1, 2],
        level: 0,
    };
    let (mut p, tree, _) = crate::optimizer::prepjointree::problem(&mut st, &lp)?
        .ok_or_else(|| pgarbor_common::PgError::internal("expected problem"))?;
    p.deconstruct(&st, tree)?;
    p.base_equalities(&st)?;
    let sj = crate::optimizer::joinrels::init_dummy_sjinfo(Relids::one(1), Relids::one(2));
    let join = Relids::one(1).with(2);
    let clauses = p.join_equalities(&st, join, Relids::one(1), Relids::one(2), false);
    let rows = p.join_rows(&st, &sj, join, &clauses, (100.0, 100.0))?;
    assert!((rows - 100.0).abs() < 1.0, "expected FK join estimate 100 rows (100*100*(1/1000)/(1/10)), got {rows}");
    Ok(())
}

#[test]
fn strict_op_with_null_const_or_null_computed_has_zero_selectivity() -> Result<()> {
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
    let null_int = BoundExpr::constant(Datum::Null, TypeId::INT4);
    let op = crate::index::op_ref(&env, 96, 0).expect("int4eq");
    let eq_null = BoundExpr::new(
        ExprKind::Op(Box::new(OpExpr {
            op,
            args: vec![BoundExpr::column(0, 1, 1, TypeId::INT4), null_int.clone()],
        })),
        TypeId::BOOL,
    );
    let problem = Problem {
        level: 0,
        entries: vec![None, None, None],
        nulls: NullSets::new(),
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
    assert!(problem.is_always_null(&null_int));
    assert_eq!(problem.share_of(&st, &eq_null, None)?, 0.0);
    Ok(())
}

#[test]
fn values_uses_expression_index_stats() -> Result<()> {
    use pgarbor_catalog::ddl::spec::{IndexKeySpec, IndexSpec};
    use pgarbor_catalog::model::stats::{ColumnStats, IndexStats, RelationStats};
    use pgarbor_catalog::model::{IndexMethod, StoredExpr};

    let (mut kv, env) = testing::bootstrapped()?;
    let mut tbl_oid = 0;
    let mut idx_oid = 0;
    let spec = CreateTableSpec {
        namespace: 2200,
        name: "expr_t".to_string(),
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
    let (_, env) = testing::run(&mut kv, &env, |t| {
        if let Some(created) = t.create_table(&spec)? {
            tbl_oid = created.table;
        }
        Ok(())
    })?;
    let idx_spec = IndexSpec {
        table: tbl_oid,
        name: Some("expr_t_ab2".to_string()),
        unique: false,
        nulls_not_distinct: false,
        method: IndexMethod::Btree,
        user_am: 0,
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
        if_not_exists: false,
        concurrently: false,
        only: false,
        tablespace: None,
    };
    let (_, env) = testing::run(&mut kv, &env, |t| {
        if let Some(created) = t.create_index(&idx_spec)? {
            idx_oid = created;
        }
        Ok(())
    })?;
    let stats = RelationStats {
        relation: tbl_oid,
        pages: 1,
        tuples: 50.0,
        indexes: vec![IndexStats {
            index: idx_oid,
            pages: 2,
            tuples: 50.0,
            columns: vec![ColumnStats {
                attnum: 1,
                inherited: false,
                null_frac: 0.0,
                width: 4,
                distinct: -1.0,
                slots: Vec::new(),
            }],
        }],
        ..RelationStats::default()
    };
    persist::put_object_version(&mut kv, &CatalogObject::Stats(Arc::new(stats)), None)?;
    let env = env.with_snapshot(CatalogSnapshot::load(&kv)?);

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
    let scan = LogicalPlan {
        node: LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
            rt_index: 1,
            source: ScanSource::Table {
                table: TableRef {
                    oid: tbl_oid,
                    schema: "public".into(),
                    name: "expr_t".into(),
                    alias: "t".into(),
                    ncols: 2,
                    col_types: vec![TypeId::INT4; 2],
                    check_as: None,
                    select_cols: Vec::new(),
                    select_acl: None,
                },
                is_virtual: false,
            },
            quals: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            policies: Vec::new(),
            reads: None,
        })),
        vars: vec![BoundExpr::column(0, 1, 1, TypeId::INT4), BoundExpr::column(0, 1, 2, TypeId::INT4)],
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    };
    let problem = Problem {
        level: 0,
        entries: vec![
            None,
            Some(super::super::initsplan::Entry {
                plan: scan,
                quals: Vec::new(),
                joins: Vec::new(),
                nulled_by: Relids::EMPTY,
                reads: Vec::new(),
                reads_directly: Relids::EMPTY,
                reads_all: Relids::EMPTY,
                read_by: Relids::EMPTY,
                rows: 50.0,
                node: None,
                others: Vec::new(),
                partial: Vec::new(),
                inherits: false,
            }),
        ],
        nulls: NullSets::new(),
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
    let add_op = crate::index::op_ref(&env, 551, 0).expect("int4pl");
    let div_op = crate::index::op_ref(&env, 528, 0).expect("int4div");
    let sum = BoundExpr::new(
        ExprKind::Op(Box::new(OpExpr {
            op: add_op,
            args: vec![BoundExpr::column(0, 1, 1, TypeId::INT4), BoundExpr::column(0, 1, 2, TypeId::INT4)],
        })),
        TypeId::INT4,
    );
    let expr = BoundExpr::new(
        ExprKind::Op(Box::new(OpExpr { op: div_op, args: vec![sum, BoundExpr::constant(Datum::Int4(2), TypeId::INT4)] })),
        TypeId::INT4,
    );
    let vals = problem.values(&st, &expr, 2.0)?;
    let Some((rel, attnum)) = vals.column else {
        panic!("expected expression-index stats column, got None");
    };
    assert_eq!(rel.known_distinct(attnum), Some(50.0));
    assert!((vals.tuples - 50.0).abs() < 1e-6);
    Ok(())
}
