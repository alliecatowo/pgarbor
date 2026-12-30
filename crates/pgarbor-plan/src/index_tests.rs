#[test]
fn pattern_prefixes_and_their_bounds() {
    let prefix = |op, pattern| pattern_prefix(op, pattern);
    assert_eq!(prefix("~~", "ab%"), Some(("ab".to_string(), false)));
    assert_eq!(prefix("~~", "a\\%b"), Some(("a%b".to_string(), true)));
    assert_eq!(prefix("~~", "%ab"), None);
    assert_eq!(prefix("~", "^abc*"), Some(("ab".to_string(), false)));
    assert_eq!(prefix("~", "^ab$"), Some(("ab".to_string(), true)));
    assert_eq!(prefix("~", "^ab|cd"), None);
    assert_eq!(prefix_upper_bound("ab"), Some("ac".to_string()));
    assert_eq!(prefix_upper_bound("a\u{10FFFF}"), Some("b".to_string()));
}

use super::*;
use super::index_candidates::bitmap_by;
use super::index_classify::{classify, pattern_prefix, prefix_upper_bound, scan_column};
use super::index_match::resized_array;
use super::index_types::KeyIdentity;
use crate::paths;
use crate::plan::{KeyEq, RangeEnd};
use crate::relstats::RelEstimate;
use pgarbor_catalog::model::IndexMethod;
use pgarbor_sql::ir::{ArrayExpr, BoolExpr, BoolOp, ScalarArrayOp, SubLinkKind};
use pgarbor_types::array::subscript::construct;
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{oids, Datum};
use crate::context::PlanContext;
use crate::context::PlanOptions;
use crate::plan::SortKeySpec;
use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec, IndexKeySpec, IndexSpec};
use pgarbor_catalog::model::relation::Persistence;
use pgarbor_catalog::{testing, RelKind};
use pgarbor_common::MemKv;
use pgarbor_sql::ir::{OpExpr, OpRef};

/// `public.t(id int4, a int4, b int4, c text)` with unique `t_pkey(id)`, `t_a(a)`, `t_a_b(a, b)`.
fn fixture() -> Result<(MemKv, CatalogEnv, Oid)> {
    let (mut kv, env) = testing::bootstrapped()?;
    let spec = CreateTableSpec {
        namespace: 2200,
        name: "t".to_string(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![
            ColumnSpec::new("id", TypeId::INT4),
            ColumnSpec::new("a", TypeId::INT4),
            ColumnSpec::new("b", TypeId::INT4),
            ColumnSpec::new("c", TypeId::TEXT),
        ],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let mut tbl: Option<Oid> = None;
    let (_r, mut env) = testing::run(&mut kv, &env, |t| {
        tbl = t.create_table(&spec)?.map(|c| c.table);
        Ok(())
    })?;
    let tbl = tbl.ok_or_else(|| PgError::internal("fixture table was not created"))?;
    let indexes: Vec<(&str, Vec<&str>, bool)> = vec![
        ("t_pkey", vec!["id"], true),
        ("t_a", vec!["a"], false),
        ("t_a_b", vec!["a", "b"], false),
    ];
    for (name, cols, unique) in indexes {
        let keys: Vec<IndexKeySpec> = cols
            .iter()
            .map(|c| IndexKeySpec {
                column: Some(c.to_string()),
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
            })
            .collect();
        let ispec = IndexSpec {
            user_am: 0,
            table: tbl,
            name: Some(name.to_string()),
            unique,
            nulls_not_distinct: false,
            method: IndexMethod::Btree,
            keys,
            include: Vec::new(),
            predicate: None,
            options: Vec::new(),
            tablespace: None,
            if_not_exists: false,
            concurrently: false,
            only: false,
        };
        let (_r, next) = testing::run(&mut kv, &env, |t| t.create_index(&ispec).map(|_| ()))?;
        env = next;
    }
    Ok((kv, env, tbl))
}

fn index_oid(env: &CatalogEnv, tbl: Oid, name: &str) -> Option<Oid> {
    env.snapshot().indexes_of(tbl).iter().find(|i| i.name == name).map(|i| i.oid)
}

fn col(attnum: i16, ty: TypeId) -> BoundExpr {
    BoundExpr::column(0, 1, attnum, ty)
}

#[test]
fn expression_key_identity_is_distinct_from_system_attributes() {
    assert_ne!(KeyIdentity::Expression(0), KeyIdentity::Column(-1));
    assert!(scan_column(&col(-1, TypeId::of(oids::TID)), 1).is_none());
}

fn int4(v: i32) -> BoundExpr {
    BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
}


fn op(name: &str, l: BoundExpr, r: BoundExpr) -> BoundExpr {
    let operator = pgarbor_types::catalog_data::operators_named(name)
        .find(|o| o.left == l.ty.oid && o.right == r.ty.oid)
        .expect("builtin comparison in test fixture");
    BoundExpr::new(
        ExprKind::Op(Box::new(OpExpr {
            op: OpRef { op: operator.oid, proc: operator.proc, name: name.to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 },
            args: vec![l, r],
        })),
        TypeId::BOOL,
    )
}

/// The query level that is nothing but `scan`.
fn plan_of(scan: LogicalScan) -> crate::logical::LogicalPlan {
    let types: Vec<TypeId> = match &scan.source {
        ScanSource::Table { table, .. } => table.col_types.clone(),
        _ => Vec::new(),
    };
    let vars: Vec<BoundExpr> = types.iter().zip(1i16..).map(|(ty, attnum)| col(attnum, *ty)).collect();
    let out = types.iter().map(|ty| OutCol { name: String::new(), ty: *ty }).collect();
    crate::logical::LogicalPlan { rels: vec![scan.rt_index], node: crate::logical::LogicalNode::Scan(Box::new(scan)), vars, out, level: 0 }
}

fn table_scan(tbl: Oid, quals: Vec<BoundExpr>) -> LogicalScan {
    LogicalScan {
        rt_index: 1,
        source: ScanSource::Table {
            table: TableRef {
                check_as: None,
                select_cols: Vec::new(),
                select_acl: None,
                oid: tbl,
                schema: "public".to_string(),
                name: "t".to_string(),
                alias: "t".to_string(),
                ncols: 4,
                col_types: vec![TypeId::INT4, TypeId::INT4, TypeId::INT4, TypeId::TEXT],
            },
            is_virtual: false,
        },
        quals,
        with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
    }
}

fn ctx_for(env: &CatalogEnv, options: PlanOptions) -> PlanContext<'_> {
    PlanContext { env, param_types: Vec::new(), param_values: None, options, rows_written: None, notices: Default::default(), functions: Default::default() }
}

fn index_scan_of(node: &PlanNode) -> Result<&IndexScan> {
    match &node.kind {
        NodeKind::IndexScan(s) => Ok(s),
        _ => Err(PgError::internal("test expected an IndexScan node")),
    }
}

#[test]
fn primary_key_equality_is_unique_point() -> Result<()> {
    let (_kv, env, tbl) = fixture()?;
    let ctx = ctx_for(&env, PlanOptions::default());
    let mut st = PlannerState::new(&ctx);
    let quals = vec![op("=", col(1, TypeId::INT4), int4(5))];
    let scan = table_scan(tbl, quals.clone());
    let node = choose_scan(&mut st, &scan, &Wanted::default())?;
    let s = index_scan_of(&node)?;
    assert_eq!(s.index.name, "t_pkey");
    assert_eq!(s.bounds.eq, vec![KeyEq::Value(int4(5))]);
    assert!(s.filter.is_none());
    let cands = candidates(&mut st, &scan, &s.table, &Wanted::default())?;
    let pk = cands.iter().find(|c| c.idx.name == "t_pkey").ok_or_else(|| PgError::internal("no t_pkey"))?;
    assert!(pk.m.as_ref().is_some_and(|m| m.unique_point));
    Ok(())
}

#[test]
fn range_bounds_on_indexed_column() -> Result<()> {
    let (_kv, env, tbl) = fixture()?;
    let ctx = ctx_for(&env, PlanOptions { enable_seqscan: false, enable_bitmapscan: false, ..PlanOptions::default() });
    let mut st = PlannerState::new(&ctx);
    let quals = vec![op(">", col(2, TypeId::INT4), int4(3)), op("<=", col(2, TypeId::INT4), int4(10))];
    let scan = table_scan(tbl, quals);
    let node = choose_scan(&mut st, &scan, &Wanted::default())?;
    let s = index_scan_of(&node)?;
    assert!(s.index.name == "t_a" || s.index.name == "t_a_b");
    assert_eq!(s.bounds.lower, Some(RangeEnd { value: int4(3), inclusive: false }));
    assert_eq!(s.bounds.upper, Some(RangeEnd { value: int4(10), inclusive: true }));
    assert!(s.bounds.eq.is_empty());
    assert!(s.filter.is_none());
    Ok(())
}

#[test]
fn composite_prefix_equality_then_range() -> Result<()> {
    let (_kv, env, tbl) = fixture()?;
    let ctx = ctx_for(&env, PlanOptions { enable_seqscan: false, enable_bitmapscan: false, ..PlanOptions::default() });
    let mut st = PlannerState::new(&ctx);
    let quals = vec![op("=", col(2, TypeId::INT4), int4(1)), op(">", col(3, TypeId::INT4), int4(2))];
    let scan = table_scan(tbl, quals);
    let node = choose_scan(&mut st, &scan, &Wanted::default())?;
    let s = index_scan_of(&node)?;
    assert_eq!(s.index.name, "t_a_b");
    assert_eq!(s.bounds.eq, vec![KeyEq::Value(int4(1))]);
    assert_eq!(s.bounds.lower, Some(RangeEnd { value: int4(2), inclusive: false }));
    Ok(())
}

#[test]
fn init_plan_output_is_an_index_value_but_a_correlated_sub_plan_is_not() {
    let sub = |args: Vec<BoundExpr>| {
        let sub = pgarbor_sql::ir::SubPlanRef {
            plan_id: 0,
            kind: SubLinkKind::Scalar,
            test: None,
            ops: Vec::new(),
            eq_ops: Vec::new(),
            args,
            use_hash: false,
            unknown_eq_false: false,
        };
        BoundExpr::new(ExprKind::SubPlan(Box::new(sub)), TypeId::INT4)
    };
    assert!(value_ok(&sub(Vec::new()), 1, false));
    assert!(!value_ok(&sub(vec![int4(1)]), 1, false));
    assert!(!value_ok(&sub(vec![col(1, TypeId::INT4)]), 1, false));
    let outer_col = BoundExpr::column(crate::join::MARK_LEVEL, 2, 1, TypeId::INT4);
    assert!(value_ok(&sub(vec![outer_col.clone()]), 1, false));
    // Outer-parameterized EXISTS subplan (partition_prune:2076).
    let exists = BoundExpr::new(
        ExprKind::SubPlan(Box::new(pgarbor_sql::ir::SubPlanRef {
            plan_id: 0,
            kind: SubLinkKind::Exists,
            test: None,
            ops: Vec::new(),
            eq_ops: Vec::new(),
            args: vec![outer_col],
            use_hash: false,
            unknown_eq_false: false,
        })),
        TypeId::BOOL,
    );
    assert!(value_ok(&exists, 1, false));
}

#[test]
fn bitmap_by_maps_or_arms_back_to_parent_or_qual() {
    let a = op("=", col(2, TypeId::INT4), int4(1));
    let b = op("=", col(3, TypeId::INT4), int4(2));
    let or_q = BoundExpr::new(ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::Or, args: vec![a.clone(), b.clone()] })), TypeId::BOOL);
    let c = op("=", col(1, TypeId::INT4), int4(3));
    assert_eq!(bitmap_by(&[or_q.clone(), c.clone()], vec![a.clone(), b.clone()]), vec![or_q.clone()]);
    assert_eq!(bitmap_by(&[or_q.clone(), c.clone()], vec![a.clone(), b.clone(), c.clone()]), vec![c.clone(), or_q.clone()]);
    // Unrelated top-level quals do not claim an OR qual.
    assert_eq!(bitmap_by(&[a.clone(), b.clone(), or_q], vec![a.clone(), b.clone()]), vec![a, b]);
}

#[test]
fn a_condition_behind_the_first_key_column_is_tested_on_the_entries() -> Result<()> {
    let (_kv, env, tbl) = fixture()?;
    let ctx = ctx_for(&env, PlanOptions { enable_seqscan: false, ..PlanOptions::default() });
    let mut st = PlannerState::new(&ctx);
    let second = op("=", col(3, TypeId::INT4), int4(2));
    let node = choose_scan(&mut st, &table_scan(tbl, vec![second.clone()]), &Wanted::default())?;
    let NodeKind::BitmapHeapScan(heap) = &node.kind else { return Err(PgError::internal("expected a bitmap scan")) };
    let NodeKind::BitmapIndexScan(search) = &heap.source.kind else { return Err(PgError::internal("expected an index")) };
    assert_eq!((search.index.name.as_str(), &search.bounds), ("t_a_b", &Some(IndexBounds::default())));
    assert_eq!((&search.index_cond, &search.tested, &heap.filter), (&vec![second.clone()], &vec![0], &None));

    let ctx = ctx_for(&env, PlanOptions { enable_seqscan: false, enable_bitmapscan: false, ..PlanOptions::default() });
    let mut st = PlannerState::new(&ctx);
    let first = op(">", col(2, TypeId::INT4), int4(1));
    let node = choose_scan(&mut st, &table_scan(tbl, vec![second.clone(), first.clone()]), &Wanted::default())?;
    let s = index_scan_of(&node)?;
    assert_eq!(s.bounds.lower, Some(RangeEnd { value: int4(1), inclusive: false }));
    assert_eq!((&s.index_cond, &s.tested, &s.filter), (&vec![first, second], &vec![1], &None));
    Ok(())
}

#[test]
fn int8_constant_on_int4_key_is_cast_to_key_type() -> Result<()> {
    let (_kv, env, tbl) = fixture()?;
    let ctx = ctx_for(&env, PlanOptions { enable_seqscan: false, enable_bitmapscan: false, ..PlanOptions::default() });
    let mut st = PlannerState::new(&ctx);
    let int8 = BoundExpr::constant(Datum::Int8(5), TypeId::INT8);
    let scan = table_scan(tbl, vec![op("=", col(2, TypeId::INT4), int8)]);
    let node = choose_scan(&mut st, &scan, &Wanted::default())?;
    let s = index_scan_of(&node)?;
    match s.bounds.eq.first() {
        Some(KeyEq::Value(v)) => {
            assert!(matches!(v.kind, ExprKind::Cast(_)));
            assert_eq!(v.ty.oid, oids::INT4);
        }
        _ => return Err(PgError::internal("expected a value equality")),
    }
    Ok(())
}

#[test]
fn order_by_desc_with_limit_scans_backward() -> Result<()> {
    let (_kv, env, tbl) = fixture()?;
    let ctx = ctx_for(&env, PlanOptions::default());
    let mut st = PlannerState::new(&ctx);
    let wanted = vec![SortKeySpec {
        expr: col(2, TypeId::INT4),
        descending: true,
        nulls_first: true,
        collation: 0,
        using_op: None,
    }];
    let scan = table_scan(tbl, Vec::new());
    let goal = paths::Goal { order: wanted.clone(), ..paths::Goal::part(10.0) };
    let rel = crate::upper::paths(&mut st, &plan_of(scan), goal)?;
    let Some(first) = rel.sorted(&wanted, true).cloned() else {
        return Err(PgError::internal("expected a scan in this order"));
    };
    let node = first.build(&mut st)?;
    let s = index_scan_of(&node)?;
    assert_eq!(s.direction, ScanDirection::Backward);
    assert!(s.filter.is_none());
    assert_eq!(s.index.keys.first().and_then(|k| k.column), Some(2));
    Ok(())
}

/// PostgreSQL 18.6 on a table that was never counted: a condition on a plain index reads a bitmap, one
/// row by its primary key does not.
#[test]
fn many_expected_rows_are_read_through_a_bitmap() -> Result<()> {
    let (_kv, env, tbl) = fixture()?;
    let ctx = ctx_for(&env, PlanOptions::default());
    let mut st = PlannerState::new(&ctx);
    let quals = vec![op(">", col(2, TypeId::INT4), int4(3))];
    let node = choose_scan(&mut st, &table_scan(tbl, quals.clone()), &Wanted::default())?;
    let NodeKind::BitmapHeapScan(heap) = &node.kind else {
        return Err(PgError::internal("expected a bitmap heap scan"));
    };
    assert_eq!((&heap.recheck, &heap.filter), (&quals, &None));
    let NodeKind::BitmapIndexScan(search) = &heap.source.kind else {
        return Err(PgError::internal("expected a bitmap index scan"));
    };
    assert!(search.probes.is_empty());
    let lower = search.bounds.as_ref().and_then(|b| b.lower.clone());
    assert_eq!(lower, Some(RangeEnd { value: int4(3), inclusive: false }));
    assert_eq!(search.index_cond, quals);
    let by_key = table_scan(tbl, vec![op("=", col(1, TypeId::INT4), int4(5))]);
    assert!(matches!(choose_scan(&mut st, &by_key, &Wanted::default())?.kind, NodeKind::IndexScan(_)));
    Ok(())
}

#[test]
fn index_scans_disabled_uses_seq_scan() -> Result<()> {
    let (_kv, env, tbl) = fixture()?;
    let options = PlanOptions { enable_indexscan: false, enable_bitmapscan: false, ..PlanOptions::default() };
    let ctx = ctx_for(&env, options);
    let mut st = PlannerState::new(&ctx);
    let scan = table_scan(tbl, vec![op("=", col(1, TypeId::INT4), int4(5))]);
    let node = choose_scan(&mut st, &scan, &Wanted::default())?;
    assert!(matches!(node.kind, NodeKind::SeqScan(_)));
    Ok(())
}

#[test]
fn sample_scan_costs_system_and_bernoulli() -> Result<()> {
    use pgarbor_catalog::model::stats::RelationStats;
    use pgarbor_sql::ir::{SampleMethod, TableSample};

    let (mut kv, env, tbl) = fixture()?;
    let mut stats = RelationStats::new(tbl);
    stats.pages = 10;
    stats.tuples = 100.0;
    let (_r, env) = testing::run(&mut kv, &env, |t| t.update_stats(tbl, |s| *s = stats))?;
    let ctx = ctx_for(&env, PlanOptions::default());
    let mut st = PlannerState::new(&ctx);
    let base_scan = table_scan(tbl, Vec::new());
    let ScanSource::Table { table, .. } = base_scan.source.clone() else {
        return Err(PgError::internal("expected table scan"));
    };
    let mk_sample = |method: SampleMethod, pct: f32| {
        let sample = TableSample {
            method,
            percent: BoundExpr::constant(Datum::Float4(pct), TypeId::FLOAT4),
            repeatable: None,
        };
        let scan = LogicalScan {
            source: ScanSource::Sample { table: table.clone(), sample: Box::new(sample.clone()) },
            ..base_scan.clone()
        };
        (scan, sample)
    };
    let (sys_scan, sys_sample) = mk_sample(SampleMethod::System, 10.0);
    let sys = sample_scan_node(&st, &sys_scan, &table, &sys_sample, Vec::new(), Vec::new(), 100.0)?;
    // PG 18.7 `cost_samplescan` for SYSTEM 10% on 10 pages / 100 rows:
    // random_page_cost(4.0) * 1 page + cpu_tuple_cost(0.01) * 10 rows = 4.10.
    assert!((sys.est.total_cost - 4.10).abs() < 1e-6, "got {}", sys.est.total_cost);
    assert!((sys.est.rows - 10.0).abs() < 1e-6, "got {}", sys.est.rows);

    let (bern_scan, bern_sample) = mk_sample(SampleMethod::Bernoulli, 10.0);
    let bern = sample_scan_node(&st, &bern_scan, &table, &bern_sample, Vec::new(), Vec::new(), 100.0)?;
    // PG 18.7 `cost_samplescan` for BERNOULLI 10% on 10 pages / 100 rows:
    // seq_page_cost(1.0) * 10 pages + cpu_tuple_cost(0.01) * 10 rows = 10.10.
    assert!((bern.est.total_cost - 10.10).abs() < 1e-6, "got {}", bern.est.total_cost);
    assert!((bern.est.rows - 10.0).abs() < 1e-6, "got {}", bern.est.rows);

    // Also check `choose` routes `ScanSource::Sample` through `sample_scan_node` and clamps pages/rows to 1.
    let (tiny_scan, _) = mk_sample(SampleMethod::System, 0.0);
    let tiny = choose_scan(&mut st, &tiny_scan, &Wanted::default())?;
    assert!((tiny.est.total_cost - 4.01).abs() < 1e-6, "got {}", tiny.est.total_cost);
    assert!((tiny.est.rows - 1.0).abs() < 1e-6, "got {}", tiny.est.rows);
    Ok(())
}

#[test]
fn bitmap_candidates_clears_ordering_on_non_ordered() -> Result<()> {
    let (_kv, env, tbl) = fixture()?;
    let id = index_oid(&env, tbl, "t_pkey").ok_or_else(|| PgError::internal("missing t_pkey"))?;
    let idx = env.snapshot().index(id).ok_or_else(|| PgError::internal("missing index"))?;
    let key = SortKeySpec { expr: col(1, TypeId::INT4), descending: false, nulls_first: false, collation: 0, using_op: None };
    let c = Candidate {
        idx,
        predicate: Vec::new(),
        m: None,
        only: None,
        ordering: vec![key.clone()],
        dir: ScanDirection::Forward,
        ordered: false,
    };
    let ordered_c = Candidate { ordered: true, ..c.clone() };
    let out_wanted = bitmap_candidates(&[c.clone(), ordered_c.clone()], true);
    assert!(out_wanted[0].ordering.is_empty());
    assert_eq!(out_wanted[1].ordering, vec![key.clone()]);
    let out_unordered = bitmap_candidates(&[c, ordered_c], false);
    assert_eq!(out_unordered[0].ordering, vec![key.clone()]);
    assert_eq!(out_unordered[1].ordering, vec![key]);
    Ok(())
}

#[test]
fn best_way_offers_seq_scan_when_loops_is_some() -> Result<()> {
    let (_kv, env, tbl) = fixture()?;
    let options = PlanOptions { enable_indexscan: false, enable_bitmapscan: false, ..PlanOptions::default() };
    let ctx = ctx_for(&env, options);
    let st = PlannerState::new(&ctx);
    let rel = RelEstimate::of(&st, tbl)?.ok_or_else(|| PgError::internal("missing rel estimate"))?;
    let scan = table_scan(tbl, Vec::new());
    let wanted = Wanted { loops: Some(5.0), ..Wanted::default() };
    let way = best_way(
        st.ctx.env,
        &st.ctx.options,
        &st.subplans,
        &scan,
        &wanted,
        &rel,
        WayCandidates { all: &[], direct: &[], bitmap: None, tids: Vec::new() },
    );
    assert!(matches!(way, Some(Way::Seq)));
    Ok(())
}

#[test]
fn empty_quals_allows_whole_index_bitmap_when_seq_and_index_disabled() -> Result<()> {
    let (_kv, env, tbl) = fixture()?;
    let options = PlanOptions { enable_seqscan: false, enable_indexscan: false, ..PlanOptions::default() };
    let ctx = ctx_for(&env, options);
    let mut st = PlannerState::new(&ctx);
    let mut scan = table_scan(tbl, Vec::new());
    scan.reads = Some(crate::logical::ScanReads { columns: vec![1], ..Default::default() });
    let ScanSource::Table { table, .. } = scan.source.clone() else {
        return Err(PgError::internal("expected table scan"));
    };
    let list = choices(&mut st, &scan, &table, &[], None)?;
    let bitmap = list.iter().find(|c| matches!(c.pick, Pick::Bitmap));
    assert!(bitmap.is_some_and(|c| c.disabled == 0), "expected enabled whole-index bitmap choice, got {list:?}");
    // Non-empty quals with empty wanted keys keep ordering so filtered catalog scans with
    // unpassed plain-column ORDER BY (`btree_index:529`) do not emit a whole-index bitmap.
    let filtered = LogicalScan { quals: vec![op("<>", col(1, TypeId::INT4), int4(1))], ..scan };
    let filtered_list = choices(&mut st, &filtered, &table, &[], None)?;
    assert!(
        filtered_list.iter().all(|c| !matches!(c.pick, Pick::Bitmap)),
        "unexpected whole-index bitmap for filtered scan with empty wanted keys: {filtered_list:?}"
    );
    Ok(())
}

#[test]
fn name_any_text_array_classifies_const_and_filters_overlong_elements() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let col_name = BoundExpr::column(0, 1, 1, TypeId::of(oids::NAME));
    let op_name_eq_text = OpRef {
        op: 254,
        proc: 247,
        name: "=".to_string(),
        volatility: Volatility::Immutable,
        strict: true,
        collation: 0,
    };
    let mk_any = |right: BoundExpr| {
        BoundExpr::new(
            ExprKind::ScalarArrayOp(Box::new(ScalarArrayOp {
                op: op_name_eq_text.clone(),
                use_or: true,
                left: col_name.clone(),
                right,
            })),
            TypeId::BOOL,
        )
    };
    let key_of = |e: &BoundExpr| scan_column(e, 1).map(|(a, ty)| (KeyIdentity::Column(a), ty));

    // Constant text[] is classified for `name` key (`subselect:3194`).
    let ok_arr = construct(oids::TEXT, vec![Datum::Text("RFAAAA".into()), Datum::Text("VJAAAA".into())], false)
        .map_err(|e| PgError::internal(e.to_string()))?;
    let ok_const = BoundExpr::constant(Datum::Array(Box::new(ok_arr)), TypeId::of(oids::TEXT_ARRAY));
    let info = classify(&env, &mk_any(ok_const.clone()), 1, 0, false, &key_of);
    assert_eq!(info.as_ref().and_then(|q| q.cmp), Some(Cmp::AnyEq));
    let kept = resized_array(&env, &ok_const, oids::NAME).ok_or_else(|| PgError::internal("missing array"))?;
    assert_eq!(kept, ok_const);

    // Overlong (>63-byte) elements are dropped so executor casts cannot truncate into false matches.
    let overlong = "a".repeat(64);
    let mixed_arr = construct(oids::TEXT, vec![Datum::Text(overlong), Datum::Text("ok".into()), Datum::Null], false)
        .map_err(|e| PgError::internal(e.to_string()))?;
    let mixed_const = BoundExpr::constant(Datum::Array(Box::new(mixed_arr)), TypeId::of(oids::TEXT_ARRAY));
    let filtered = resized_array(&env, &mixed_const, oids::NAME).ok_or_else(|| PgError::internal("missing filtered"))?;
    let ExprKind::Const(Datum::Array(arr)) = filtered.kind else {
        return Err(PgError::internal("expected constant array"));
    };
    assert_eq!(arr.items, vec![Datum::Text("ok".into()), Datum::Null]);

    // Non-constant text[] is rejected to avoid truncation hazard at runtime.
    let non_const = BoundExpr::new(
        ExprKind::Array(Box::new(ArrayExpr {
            elements: vec![BoundExpr::constant(Datum::Text("RFAAAA".into()), TypeId::TEXT)],
            elem_type: oids::TEXT,
            multidims: false,
        })),
        TypeId::of(oids::TEXT_ARRAY),
    );
    assert!(classify(&env, &mk_any(non_const), 1, 0, false, &key_of).is_none());
    Ok(())
}
