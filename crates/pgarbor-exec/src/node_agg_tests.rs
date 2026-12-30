use super::*;
use std::collections::VecDeque;
use std::cell::Cell;

use pgarbor_common::Oid;
use pgarbor_plan::plan::SortKeySpec;
use pgarbor_types::oids;

use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::Runtime;

/// Feeds fixed rows; `rescan` restarts them.
struct VecSource {
    original: Vec<Row>,
    rows: VecDeque<Row>,
}

impl RowSource for VecSource {
    fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
        Ok(self.rows.pop_front())
    }
    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.rows = self.original.iter().cloned().collect();
        Ok(())
    }
}

fn int4() -> TypeId {
    TypeId { oid: oids::INT4, typmod: -1 }
}

fn int8() -> TypeId {
    TypeId { oid: oids::INT8, typmod: -1 }
}

fn text() -> TypeId {
    TypeId { oid: oids::TEXT, typmod: -1 }
}

fn bool_ty() -> TypeId {
    TypeId { oid: oids::BOOL, typmod: -1 }
}

fn call(agg: Oid, args: Vec<BoundExpr>, arg_types: Vec<TypeId>, result: TypeId) -> AggCall {
    AggCall {
        agg,
        name: "agg".to_string(),
        args,
        direct_args: Vec::new(),
        distinct: false,
        filter: None,
        order_by: Vec::new(),
        star: false,
        result_type: result,
        arg_types,
    }
}

fn count_star() -> AggCall {
    AggCall { star: true, ..call(2803, Vec::new(), Vec::new(), int8()) }
}

fn sum_int4(col: u32) -> AggCall {
    call(2108, vec![BoundExpr::input_ref(col, int4())], vec![int4()], int8())
}

fn operator(
    input: Vec<Row>,
    keys: Vec<BoundExpr>,
    aggs: Vec<AggCall>,
    grouping: Option<Vec<Vec<usize>>>,
    sorted: bool,
) -> Result<AggregateOp> {
    let nkeys = keys.len();
    let grouping_flag = grouping.is_some();
    let set_lists: Vec<Vec<usize>> = match &grouping {
        Some(lists) => lists.clone(),
        None => vec![(0..nkeys).collect()],
    };
    let mut sets = Vec::new();
    for members in &set_lists {
        sets.push(make_set(members, &keys)?);
    }
    let tables: Vec<SetTable> = (0..sets.len()).map(|_| SetTable::default()).collect();
    let key_types = keys.iter().map(|k| (k.ty, k.collation)).collect();
    let calls: Vec<AggCallRt> = aggs.iter().map(build_call).collect();
    let source = VecSource { original: input.clone(), rows: input.into() };
    Ok(AggregateOp {
        input: Box::new(source), rollups: Vec::new(), queue: Default::default(),
        sorted_mode: sorted && !grouping_flag && nkeys > 0, keys, key_types, calls, sets,
        grouping: grouping_flag, having: None, ticks: 0, consumed: false, tables,
        emit_set: 0, emit_idx: 0, input_done: false, cur: None, memory: None, removed: 0,
        split: Default::default(), place: None, merge: Vec::new(), spill_disk: SpillDiskUsage::new(),
        spill_batches: Vec::new(), spill_stats: HashSpillStats { batches: 1, ..HashSpillStats::default() },
        fast_plain: None, fast_int_hash: None, fast_state: FastIntHashState::default(), fast_out: VecDeque::new(),
    })
}

fn drain(op: &mut AggregateOp, ex: &mut Executor) -> Result<Vec<Row>> {
    let mut out = Vec::new();
    while let Some(row) = op.next(ex)? {
        out.push(row);
    }
    Ok(out)
}

/// Run `f` over an executor backed by the test catalog and an in-memory transaction.
fn with_executor<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let guc = NoGuc;
    let services = NoServices;
    let rng = Cell::new(12345u128);
    let se = SessionEnv::new(env, pgarbor_types::IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut txn = MemTxn::new();
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    f(&mut ex)
}

#[test]
fn grouping_set_masks_for_two_keys() {
    // GROUPING SETS ((a), (b), ()) over two keys: masks 2, 1 and 3.
    let keys = vec![BoundExpr::input_ref(0, int4()), BoundExpr::input_ref(1, int4())];
    let a = make_set(&[0], &keys).expect("set a");
    let b = make_set(&[1], &keys).expect("set b");
    let empty = make_set(&[], &keys).expect("empty set");
    assert_eq!((a.mask, b.mask, empty.mask), (2, 1, 3));
}

#[test]
fn grouping_set_rejects_unknown_key() {
    let keys = vec![BoundExpr::input_ref(0, int4())];
    assert!(make_set(&[1], &keys).is_err());
}

#[test]
fn build_call_records_argument_key_columns() {
    let c = build_call(&sum_int4(0));
    assert_eq!(c.distinct_cols.len(), 1);
    assert!(c.order_exprs.is_empty());
    assert!(c.sort_keys.is_empty());
}

#[test]
fn plain_count_star_over_empty_input_yields_one_row() {
    let mut op = operator(Vec::new(), Vec::new(), vec![count_star()], None, false).expect("op");
    let rows = with_executor(|ex| drain(&mut op, ex)).expect("run");
    assert_eq!(rows, vec![vec![Datum::Int8(0)]]);
}

#[test]
fn plain_sum_over_empty_input_is_null() {
    let mut op = operator(Vec::new(), Vec::new(), vec![sum_int4(0)], None, false).expect("op");
    let rows = with_executor(|ex| drain(&mut op, ex)).expect("run");
    assert_eq!(rows, vec![vec![Datum::Null]]);
}

#[test]
fn hashed_sum_groups_in_first_appearance_order_with_null_key() {
    let input = vec![
        vec![Datum::Int4(1), Datum::Int4(10)],
        vec![Datum::Null, Datum::Int4(5)],
        vec![Datum::Int4(1), Datum::Int4(20)],
        vec![Datum::Null, Datum::Int4(7)],
    ];
    let mut op = operator(input, vec![BoundExpr::input_ref(0, int4())], vec![sum_int4(1)], None, false)
        .expect("op");
    let rows = with_executor(|ex| drain(&mut op, ex)).expect("run");
    assert_eq!(
        rows,
        vec![
            vec![Datum::Int4(1), Datum::Int8(30)],
            vec![Datum::Null, Datum::Int8(12)],
        ]
    );
}

#[test]
fn grouping_sets_emit_masks_and_empty_set_row() {
    let keys = vec![BoundExpr::input_ref(0, int4()), BoundExpr::input_ref(1, int4())];
    let sets = Some(vec![vec![0], vec![1], vec![]]);
    let input = vec![vec![Datum::Int4(1), Datum::Int4(2)]];
    let mut op = operator(input, keys.clone(), vec![count_star()], sets.clone(), false).expect("op");
    let rows = with_executor(|ex| drain(&mut op, ex)).expect("run");
    assert_eq!(
        rows,
        vec![
            vec![Datum::Int4(1), Datum::Null, Datum::Int8(1), Datum::Int8(2)],
            vec![Datum::Null, Datum::Int4(2), Datum::Int8(1), Datum::Int8(1)],
            vec![Datum::Null, Datum::Null, Datum::Int8(1), Datum::Int8(3)],
        ]
    );
    let mut empty_op = operator(Vec::new(), keys, vec![count_star()], sets, false).expect("op");
    let empty_rows = with_executor(|ex| drain(&mut empty_op, ex)).expect("run");
    assert_eq!(empty_rows, vec![vec![Datum::Null, Datum::Null, Datum::Int8(0), Datum::Int8(3)]]);
}

#[test]
fn string_agg_respects_order_by() {
    let mut agg = call(
        3538,
        vec![BoundExpr::input_ref(0, text()), BoundExpr::constant(Datum::Text(",".to_string()), text())],
        vec![text(), text()],
        text(),
    );
    agg.order_by = vec![SortKeySpec {
        expr: BoundExpr::input_ref(1, int4()),
        descending: true,
        nulls_first: false,
        collation: 0,
        using_op: None,
    }];
    let input = vec![
        vec![Datum::Text("a".to_string()), Datum::Int4(1)],
        vec![Datum::Text("c".to_string()), Datum::Int4(3)],
        vec![Datum::Text("b".to_string()), Datum::Int4(2)],
    ];
    let mut op = operator(input, Vec::new(), vec![agg], None, false).expect("op");
    let rows = with_executor(|ex| drain(&mut op, ex)).expect("run");
    assert_eq!(rows, vec![vec![Datum::Text("c,b,a".to_string())]]);
}

#[test]
fn count_distinct_skips_duplicates_and_nulls() {
    let mut agg = call(2147, vec![BoundExpr::input_ref(0, int4())], vec![int4()], int8());
    agg.distinct = true;
    let input = vec![
        vec![Datum::Int4(1)],
        vec![Datum::Int4(1)],
        vec![Datum::Null],
        vec![Datum::Int4(2)],
    ];
    let mut op = operator(input, Vec::new(), vec![agg], None, false).expect("op");
    let rows = with_executor(|ex| drain(&mut op, ex)).expect("run");
    assert_eq!(rows, vec![vec![Datum::Int8(2)]]);
}

#[test]
fn filter_clause_restricts_input_rows() {
    let mut agg = sum_int4(1);
    agg.filter = Some(BoundExpr::input_ref(0, bool_ty()));
    let input = vec![
        vec![Datum::Bool(true), Datum::Int4(4)],
        vec![Datum::Bool(false), Datum::Int4(100)],
        vec![Datum::Null, Datum::Int4(1000)],
        vec![Datum::Bool(true), Datum::Int4(6)],
    ];
    let mut op = operator(input, Vec::new(), vec![agg], None, false).expect("op");
    let rows = with_executor(|ex| drain(&mut op, ex)).expect("run");
    assert_eq!(rows, vec![vec![Datum::Int8(10)]]);
}

#[test]
fn sorted_strategy_streams_consecutive_groups() {
    let input = vec![
        vec![Datum::Int4(1), Datum::Int4(1)],
        vec![Datum::Int4(1), Datum::Int4(2)],
        vec![Datum::Int4(2), Datum::Int4(3)],
    ];
    let mut op = operator(input, vec![BoundExpr::input_ref(0, int4())], vec![sum_int4(1)], None, true)
        .expect("op");
    let rows = with_executor(|ex| drain(&mut op, ex)).expect("run");
    assert_eq!(
        rows,
        vec![
            vec![Datum::Int4(1), Datum::Int8(3)],
            vec![Datum::Int4(2), Datum::Int8(3)],
        ]
    );
}

#[test]
fn having_filters_finalized_groups() {
    let input = vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]];
    let mut op = operator(input, Vec::new(), vec![count_star()], None, false).expect("op");
    op.having = Some(BoundExpr::bool_const(false));
    let rows = with_executor(|ex| drain(&mut op, ex)).expect("run");
    assert!(rows.is_empty());
}

struct WorkMemGuc(&'static str);

impl crate::context::GucAccess for WorkMemGuc {
    fn get(&self, name: &str) -> Option<String> {
        if name.eq_ignore_ascii_case("work_mem") { Some(self.0.to_string()) } else { None }
    }
    fn set(&self, name: &str, value: &str, is_local: bool) -> Result<String> {
        NoGuc.set(name, value, is_local)
    }
    fn check_setting(&self, name: &str, value: &str) -> Result<()> {
        NoGuc.check_setting(name, value)
    }
    fn check_reset(&self, name: &str) -> Result<()> {
        NoGuc.check_reset(name)
    }
    fn check_parameter_name(&self, name: &str) -> Result<()> {
        NoGuc.check_parameter_name(name)
    }
    fn settings(&self) -> Result<Vec<pgarbor_catalog::session::SettingRow>> {
        NoGuc.settings()
    }
}

fn with_work_mem<T>(work_mem: &'static str, f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let guc = WorkMemGuc(work_mem);
    let services = NoServices;
    let rng = Cell::new(12345u128);
    let se = SessionEnv::new(env, pgarbor_types::IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut txn = MemTxn::new();
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    f(&mut ex)
}

#[test]
fn hashed_agg_spills_to_disk_and_matches_in_memory() {
    let input: Vec<Row> = (1..=6000i32)
        .map(|i| vec![Datum::Int4((i * 7919) % 3000), Datum::Int4(i)])
        .collect();

    let in_mem_rows = with_work_mem("16MB", |ex| {
        let mut op = operator(
            input.clone(),
            vec![BoundExpr::input_ref(0, int4())],
            vec![count_star(), sum_int4(1)],
            None,
            false,
        )?;
        let out = drain(&mut op, ex)?;
        assert!(!op.spill_stats().spilled);
        assert_eq!(op.spill_stats().batches, 1);
        assert_eq!(op.spill_stats().disk_kilobytes, 0);
        Ok(out)
    })
    .expect("in-memory hash agg");

    let (spilled_rows, stats) = with_work_mem("64kB", |ex| {
        let mut op = operator(
            input,
            vec![BoundExpr::input_ref(0, int4())],
            vec![count_star(), sum_int4(1)],
            None,
            false,
        )?;
        let out = drain(&mut op, ex)?;
        assert_eq!(op.spill_disk.current_bytes(), 0);
        Ok((out, op.spill_stats()))
    })
    .expect("spilled hash agg");

    assert!(stats.spilled);
    assert!(stats.batches > 1);
    assert!(stats.disk_kilobytes > 0);
    assert_eq!(spilled_rows.len(), 3000);

    let key = |r: &Row| match r[0] {
        Datum::Int4(v) => v,
        _ => -1,
    };
    let mut a = in_mem_rows;
    let mut b = spilled_rows;
    a.sort_by_key(key);
    b.sort_by_key(key);
    assert_eq!(b, a);
}

#[test]
fn final_agg_over_sort_append_combines_in_sorted_order_and_keeps_stats_slots() {
    use pgarbor_plan::plan::{AppendNode, OutCol, SortNode, ValuesScan};
    let make_part = |values: Vec<Vec<i32>>| {
        let rows: Vec<Vec<BoundExpr>> = values
            .into_iter()
            .map(|r| vec![BoundExpr::constant(Datum::Int4(r[0]), int4()), BoundExpr::constant(Datum::Int4(r[1]), int4())])
            .collect();
        let vscan = PlanNode::new(
            NodeKind::ValuesScan(ValuesScan::new(rows, None)),
            vec![OutCol { name: "k".into(), ty: int4() }, OutCol { name: "v".into(), ty: int4() }],
        );
        PlanNode::new(
            NodeKind::Aggregate(Box::new(AggregateNode {
                split: AggSplit::Partial,
                strategy: AggStrategy::Hashed,
                input: vscan,
                group_keys: vec![BoundExpr::input_ref(0, int4())],
                aggs: vec![sum_int4(1)],
                grouping_sets: None,
                expected_groups: vec![2.0],
                rollups: Vec::new(),
                dependent: Vec::new(),
                key_order: Vec::new(),
                having: None,
            })),
            vec![OutCol { name: "k".into(), ty: int4() }, OutCol { name: "sum".into(), ty: int8() }],
        )
    };
    let append = PlanNode::new(
        NodeKind::Append(AppendNode {
            children: vec![make_part(vec![vec![3, 10], vec![1, 5]]), make_part(vec![vec![2, 7], vec![1, 4]])],
            ..AppendNode::default()
        }),
        vec![OutCol { name: "k".into(), ty: int4() }, OutCol { name: "sum".into(), ty: int8() }],
    );
    let sort = PlanNode::new(
        NodeKind::Sort(Box::new(SortNode {
            input: append,
            keys: vec![SortKeySpec { expr: BoundExpr::input_ref(0, int4()), descending: false, nulls_first: false, collation: 0, using_op: None }],
            limit: None,
            presorted: 0,
        })),
        vec![OutCol { name: "k".into(), ty: int4() }, OutCol { name: "sum".into(), ty: int8() }],
    );
    let final_node = AggregateNode {
        split: AggSplit::Final,
        strategy: AggStrategy::Sorted,
        input: sort,
        group_keys: vec![BoundExpr::input_ref(0, int4())],
        aggs: vec![sum_int4(1)],
        grouping_sets: None,
        expected_groups: vec![3.0],
        rollups: Vec::new(),
        dependent: Vec::new(),
        key_order: Vec::new(),
        having: None,
    };
    let final_node = PlanNode::new(
        NodeKind::Aggregate(Box::new(final_node)),
        vec![OutCol { name: "k".into(), ty: int4() }, OutCol { name: "sum".into(), ty: int8() }],
    );
    let plan = pgarbor_plan::plan::Plan {
        kind: pgarbor_plan::plan::PlanKind::Select,
        root: final_node.clone(),
        subplans: Vec::new(),
        ctes: Vec::new(),
        output: Vec::new(),
        param_types: Vec::new(),
        view_access: Vec::new(),
        depends_on_role: false,
        deps: Default::default(),
        unscanned: Vec::new(),
        partitioned: Vec::new(),
        catalog_version: Default::default(),
    };
    let NodeKind::Aggregate(final_agg) = &final_node.kind else {
        panic!("expected aggregate");
    };
    with_executor(|ex| {
        let stats = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut b = BuildCtx::new(&plan, ex.cx);
        b.stats = Some(std::rc::Rc::clone(&stats));
        let _root_idx = b.number();
        let mut op = build_aggregate(&final_node, final_agg, &mut b)?;
        // Final (0), Sort (1), Append (2), Partial1 (3), Values1 (4), Partial2 (5), Values2 (6)
        assert_eq!(stats.borrow().len(), 7);
        let mut out = Vec::new();
        while let Some(row) = op.next(ex)? {
            out.push(row);
        }
        assert_eq!(
            out,
            vec![
                vec![Datum::Int4(1), Datum::Int8(9)],
                vec![Datum::Int4(2), Datum::Int8(7)],
                vec![Datum::Int4(3), Datum::Int8(10)],
            ]
        );
        assert_eq!(stats.borrow()[1].loops, 1);
        assert_eq!(stats.borrow()[1].rows, 4.0);
        Ok(())
    })
    .expect("final agg over sort->append");
}

#[path = "node_agg_extra_tests.rs"]
mod extra;
