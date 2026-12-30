use std::cell::Cell;
use std::collections::VecDeque;

use pgarbor_sql::ir::{ExprKind, BoundExpr};
use pgarbor_types::context::IoConfig;
use pgarbor_types::TypeId;

use super::*;
use crate::context::{ExecContext, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::Runtime;
use crate::{NoGuc, NoServices};

/// Input operator that yields preset rows and counts how many were pulled.
struct VecSource {
    rows: VecDeque<Row>,
    pulls: std::rc::Rc<Cell<u32>>,
}

impl RowSource for VecSource {
    fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
        self.pulls.set(self.pulls.get() + 1);
        Ok(self.rows.pop_front())
    }
    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        Ok(())
    }
}

fn row(v: i64) -> Row {
    vec![Datum::Int8(v)]
}

fn int8_const(v: i64) -> BoundExpr {
    BoundExpr { kind: ExprKind::Const(Datum::Int8(v)), ty: TypeId::INT8, collation: 0 }
}

fn with_executor<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let guc = NoGuc;
    let services = NoServices;
    let rng = Cell::new(1u128);
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut txn = MemTxn::new();
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    f(&mut ex)
}

fn limit_op(input: Box<dyn RowSource>, count: Option<BoundExpr>, offset: Option<BoundExpr>) -> LimitOp {
    LimitOp {
        input,
        count,
        offset,
        with_ties: false,
        ties_keys: Vec::new(),
        started: false,
        over: Over::No,
        last: None,
        limit: None,
        to_skip: 0,
        emitted: 0,
        last_keys: Vec::new(),
        ticks: 0,
    }
}

fn drain(op: &mut dyn RowSource, ex: &mut Executor) -> Result<Vec<Row>> {
    let mut out = Vec::new();
    while let Some(r) = op.next(ex)? {
        out.push(r);
    }
    Ok(out)
}

#[test]
fn limit_without_bounds_passes_rows_through() {
    let pulls = std::rc::Rc::new(Cell::new(0));
    let src = VecSource { rows: VecDeque::from(vec![row(1), row(2)]), pulls: pulls.clone() };
    let out = with_executor(|ex| {
        let mut op = limit_op(Box::new(src), None, None);
        drain(&mut op, ex)
    });
    assert_eq!(out.ok().expect("limit without bounds"), vec![row(1), row(2)]);
    assert_eq!(pulls.get(), 3);
}

#[test]
fn limit_zero_pulls_no_input_row() {
    let pulls = std::rc::Rc::new(Cell::new(0));
    let src = VecSource { rows: VecDeque::from(vec![row(1), row(2)]), pulls: pulls.clone() };
    let out = with_executor(|ex| {
        let mut op = limit_op(Box::new(src), Some(int8_const(0)), None);
        drain(&mut op, ex)
    });
    assert!(out.ok().expect("limit 0").is_empty());
    assert_eq!(pulls.get(), 0);
}

#[test]
fn negative_limit_is_2201w() {
    let src = VecSource { rows: VecDeque::from(vec![row(1)]), pulls: std::rc::Rc::new(Cell::new(0)) };
    let err = with_executor(|ex| {
        let mut op = limit_op(Box::new(src), Some(int8_const(-1)), None);
        drain(&mut op, ex)
    });
    assert!(err.is_err());
}

#[test]
fn offset_skips_rows_then_limits() {
    let src = VecSource {
        rows: VecDeque::from(vec![row(1), row(2), row(3), row(4)]),
        pulls: std::rc::Rc::new(Cell::new(0)),
    };
    let out = with_executor(|ex| {
        let mut op = limit_op(Box::new(src), Some(int8_const(2)), Some(int8_const(1)));
        drain(&mut op, ex)
    });
    assert_eq!(out.ok().expect("offset"), vec![row(2), row(3)]);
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

struct ReplaySource {
    original: Vec<Row>,
    at: usize,
}

impl RowSource for ReplaySource {
    fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
        let r = self.original.get(self.at).cloned();
        if r.is_some() {
            self.at += 1;
        }
        Ok(r)
    }
    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.at = 0;
        Ok(())
    }
}

fn with_work_mem<T>(work_mem: &'static str, f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let guc = WorkMemGuc(work_mem);
    let services = NoServices;
    let rng = Cell::new(1u128);
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut txn = MemTxn::new();
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    f(&mut ex)
}

fn make_sort_op(rows: Vec<Row>, rewinds: bool, measured: bool) -> SortOp {
    let key_spec = pgarbor_plan::plan::SortKeySpec {
        expr: BoundExpr::input_ref(0, TypeId::INT8),
        descending: false,
        nulls_first: false,
        collation: 0,
        using_op: None,
    };
    SortOp {
        locks: Vec::new(),
        current: None,
        input: Box::new(ReplaySource { original: rows, at: 0 }),
        keys: vec![SortKeyRt::from_spec(&key_spec)],
        limit: None,
        rows: Vec::new(),
        spilled: None,
        spill_disk: SpillDiskUsage::new(),
        rewinds,
        scrollable: false,
        walk: Walk::default(),
        filled: false,
        filled_epoch: 0,
        filled_no_params: true,
        cur_no_params: true,
        ticks: 0,
        measured: measured.then(|| (vec![TypeId::INT8, TypeId::TEXT], rewinds)),
        report: None,
    }
}

#[test]
fn external_merge_sort_spills_and_matches_in_memory() {
    let count = 2500i64;
    let input: Vec<Row> = (1..=count)
        .map(|i| vec![Datum::Int8((i * 7919) % count), Datum::Text("xxxxxxxxxxxxxxxxxxxx".to_string())])
        .collect();
    let mut expected = input.clone();
    expected.sort_by_key(|r| match &r[0] {
        Datum::Int8(v) => *v,
        _ => -1,
    });

    let (got, spilled, disk_kb, report) = with_work_mem("64kB", |ex| {
        let mut op = make_sort_op(input.clone(), false, true);
        let out = drain(&mut op, ex)?;
        assert_eq!(op.spill_disk.current_bytes(), 0);
        Ok((out, op.did_spill(), op.spill_peak_kilobytes(), op.report))
    })
    .expect("external merge sort");

    assert!(spilled);
    assert!(disk_kb > 0);
    assert_eq!(got, expected);
    let report = report.expect("sort report");
    assert_eq!(report.method, SortMethod::ExternalMerge);
    assert!(report.space.disk);
    assert!(report.space.kilobytes > 0);
}

#[test]
fn external_sort_supports_rescan_and_backward_scroll() {
    let count = 2500i64;
    let input: Vec<Row> = (1..=count)
        .map(|i| vec![Datum::Int8((i * 7919) % count), Datum::Text("yyyyyyyyyyyyyyyyyyyy".to_string())])
        .collect();
    let mut expected = input.clone();
    expected.sort_by_key(|r| match &r[0] {
        Datum::Int8(v) => *v,
        _ => -1,
    });

    with_work_mem("64kB", |ex| {
        let mut op = make_sort_op(input, true, true);
        assert!(op.read_both_ways());
        let forward = drain(&mut op, ex)?;
        assert!(op.did_spill());
        assert_eq!(forward, expected);
        let report = op.report.expect("report");
        assert_eq!(report.method, SortMethod::ExternalSort);
        assert!(report.space.disk);

        // Backward scan from EOF returns all rows in exact reverse order.
        let mut backward = Vec::new();
        while let Some(r) = op.prev(ex)? {
            backward.push(r);
        }
        backward.reverse();
        assert_eq!(backward, expected);

        // Rescan reuses the materialized single run.
        op.rescan(ex, &[])?;
        let second = drain(&mut op, ex)?;
        assert_eq!(second, expected);
        Ok(())
    })
    .expect("scrollable external sort");
}

struct PartialTestSource {
    called: std::rc::Rc<Cell<usize>>,
}

impl RowSource for PartialTestSource {
    fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
        Ok(None)
    }
    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        Ok(())
    }
    fn take_partial(&mut self, _ex: &mut Executor) -> Result<Option<Vec<crate::node_agg::PartialGroups>>> {
        self.called.set(self.called.get() + 1);
        Ok(Some(Vec::new()))
    }
}

#[test]
fn sort_take_partial_passes_through_only_without_limit() -> Result<()> {
    with_work_mem("64kB", |ex| {
        let called = std::rc::Rc::new(Cell::new(0usize));
        let mut unlimited = SortOp {
            locks: Vec::new(),
            current: None,
            input: Box::new(PartialTestSource { called: std::rc::Rc::clone(&called) }),
            keys: Vec::new(),
            limit: None,
            rows: Vec::new(),
            spilled: None,
            spill_disk: SpillDiskUsage::new(),
            rewinds: false,
            scrollable: false,
            walk: Walk::default(),
            filled: false,
            filled_epoch: 0,
            filled_no_params: true,
            cur_no_params: true,
            ticks: 0,
            measured: None,
            report: None,
        };
        assert!(unlimited.take_partial(ex)?.is_some());
        assert_eq!(called.get(), 1);

        let mut limited = SortOp {
            limit: Some(5),
            input: Box::new(PartialTestSource { called: std::rc::Rc::clone(&called) }),
            ..unlimited
        };
        assert!(limited.take_partial(ex)?.is_none());
        assert_eq!(called.get(), 1);
        Ok(())
    })
}

fn make_typed_sort_op(
    rows: Vec<Row>,
    ty: TypeId,
    descending: bool,
    nulls_first: bool,
    limit: Option<usize>,
    rewinds: bool,
) -> SortOp {
    let key_spec = pgarbor_plan::plan::SortKeySpec {
        expr: BoundExpr::input_ref(0, ty),
        descending,
        nulls_first,
        collation: 0,
        using_op: None,
    };
    SortOp {
        locks: Vec::new(),
        current: None,
        input: Box::new(ReplaySource { original: rows, at: 0 }),
        keys: vec![SortKeyRt::from_spec(&key_spec)],
        limit,
        rows: Vec::new(),
        spilled: None,
        spill_disk: SpillDiskUsage::new(),
        rewinds,
        scrollable: false,
        walk: Walk::default(),
        filled: false,
        filled_epoch: 0,
        filled_no_params: true,
        cur_no_params: true,
        ticks: 0,
        measured: None,
        report: None,
    }
}

#[test]
fn fast_scalar_sort_matches_reference_all_types_and_directions() -> Result<()> {
    let datasets: Vec<(TypeId, Vec<Row>)> = vec![
        (
            TypeId::INT2,
            vec![
                vec![Datum::Int2(3), Datum::Int4(0)],
                vec![Datum::Null, Datum::Int4(1)],
                vec![Datum::Int2(i16::MIN), Datum::Int4(2)],
                vec![Datum::Int2(i16::MAX), Datum::Int4(3)],
                vec![Datum::Int2(0), Datum::Int4(4)],
                vec![Datum::Int2(-1), Datum::Int4(5)],
                vec![Datum::Int2(3), Datum::Int4(6)],
            ],
        ),
        (
            TypeId::INT4,
            vec![
                vec![Datum::Int4(i32::MAX), Datum::Int4(0)],
                vec![Datum::Null, Datum::Int4(1)],
                vec![Datum::Int4(-42), Datum::Int4(2)],
                vec![Datum::Int4(i32::MIN), Datum::Int4(3)],
                vec![Datum::Int4(0), Datum::Int4(4)],
                vec![Datum::Null, Datum::Int4(5)],
                vec![Datum::Int4(7), Datum::Int4(6)],
            ],
        ),
        (
            TypeId::INT8,
            vec![
                vec![Datum::Int8(i64::MAX), Datum::Int4(0)],
                vec![Datum::Int8(i64::MIN), Datum::Int4(1)],
                vec![Datum::Null, Datum::Int4(2)],
                vec![Datum::Int8(-1), Datum::Int4(3)],
                vec![Datum::Int8(0), Datum::Int4(4)],
                vec![Datum::Int8(1), Datum::Int4(5)],
                vec![Datum::Int8(i64::MIN + 1), Datum::Int4(6)],
                vec![Datum::Int8(i64::MAX - 1), Datum::Int4(7)],
            ],
        ),
        (
            TypeId::BOOL,
            vec![
                vec![Datum::Bool(true), Datum::Int4(0)],
                vec![Datum::Null, Datum::Int4(1)],
                vec![Datum::Bool(false), Datum::Int4(2)],
                vec![Datum::Bool(true), Datum::Int4(3)],
                vec![Datum::Null, Datum::Int4(4)],
            ],
        ),
    ];

    with_executor(|ex| {
        for (ty, input) in &datasets {
            for desc in [false, true] {
                for nulls_first in [false, true] {
                    let key_spec = pgarbor_plan::plan::SortKeySpec {
                        expr: BoundExpr::input_ref(0, *ty),
                        descending: desc,
                        nulls_first,
                        collation: 0,
                        using_op: None,
                    };
                    let keys = vec![SortKeyRt::from_spec(&key_spec)];
                    let mut fast = input.clone();
                    assert!(try_fast_scalar_sort(&keys, &mut fast), "expected fast path for {ty:?}");

                    let mut reference = input.clone();
                    sort_rows(ex, &keys, &mut reference)?;

                    // Verify key ordering matches reference datum-by-datum (ties allowed to reorder).
                    let fast_keys: Vec<Datum> = fast.iter().map(|r| r[0].clone()).collect();
                    let ref_keys: Vec<Datum> = reference.iter().map(|r| r[0].clone()).collect();
                    assert_eq!(fast_keys, ref_keys, "mismatch for {ty:?} desc={desc} nf={nulls_first}");
                }
            }
        }
        Ok(())
    })
}

#[test]
fn fast_scalar_sort_float8_special_values_pg_total_order() -> Result<()> {
    let input: Vec<Row> = vec![
        vec![Datum::Float8(1.0)],
        vec![Datum::Null],
        vec![Datum::Float8(f64::NAN)],
        vec![Datum::Float8(f64::NEG_INFINITY)],
        vec![Datum::Float8(-0.0)],
        vec![Datum::Float8(f64::INFINITY)],
        vec![Datum::Float8(0.0)],
        vec![Datum::Float8(-f64::MAX)],
        vec![Datum::Float8(-f64::NAN)],
        vec![Datum::Float8(f64::MAX)],
        vec![Datum::Float8(-1e-308)],
        vec![Datum::Float8(1e-308)],
    ];
    // Canonical PG ASC order of non-NULL float8 values (bits checked for -0.0/0.0 grouping and NaN equality).
    let rank = |d: &Datum| -> (u8, u64) {
        match d {
            Datum::Null => (2, 0),
            Datum::Float8(v) => (0, float8_order_key(*v)),
            _ => (3, 0),
        }
    };

    for desc in [false, true] {
        for nulls_first in [false, true] {
            let mut rows = input.clone();
            let key_spec = pgarbor_plan::plan::SortKeySpec {
                expr: BoundExpr::input_ref(0, TypeId::FLOAT8),
                descending: desc,
                nulls_first,
                collation: 0,
                using_op: None,
            };
            let keys = vec![SortKeyRt::from_spec(&key_spec)];
            assert!(try_fast_scalar_sort(&keys, &mut rows));

            let mut prev: Option<(u8, u64)> = None;
            for r in &rows {
                let cur = rank(&r[0]);
                let cur_key = match (&r[0], nulls_first) {
                    (Datum::Null, true) => (0u8, 0u64),
                    (Datum::Null, false) => (2u8, 0u64),
                    _ if desc => (1u8, !cur.1),
                    _ => (1u8, cur.1),
                };
                if let Some(p) = prev {
                    assert!(p <= cur_key, "out of order for desc={desc} nf={nulls_first}: {p:?} > {cur_key:?}");
                }
                prev = Some(cur_key);
            }

            // Specifically assert NaN > +Inf and -0.0 == +0.0 ordering.
            let non_null: Vec<f64> = rows
                .iter()
                .filter_map(|r| match r[0] {
                    Datum::Float8(v) => Some(v),
                    _ => None,
                })
                .collect();
            if !desc {
                assert_eq!(non_null[0], f64::NEG_INFINITY);
                assert!(non_null[non_null.len() - 1].is_nan());
                assert!(non_null[non_null.len() - 2].is_nan());
                assert_eq!(non_null[non_null.len() - 3], f64::INFINITY);
                let z = non_null.iter().position(|v| *v == 0.0).expect("zero");
                assert_eq!(non_null[z + 1], 0.0);
            } else {
                assert!(non_null[0].is_nan());
                assert!(non_null[1].is_nan());
                assert_eq!(non_null[2], f64::INFINITY);
                assert_eq!(non_null[non_null.len() - 1], f64::NEG_INFINITY);
            }
        }
    }
    Ok(())
}

#[test]
fn fast_scalar_sort_scroll_rescan_topn_and_fallbacks() -> Result<()> {
    let input: Vec<Row> = [40i64, 10, 30, 20, 50, 10]
        .into_iter()
        .map(|v| vec![Datum::Int8(v)])
        .collect();
    let expected: Vec<Row> = [10i64, 10, 20, 30, 40, 50]
        .into_iter()
        .map(|v| vec![Datum::Int8(v)])
        .collect();

    // Scrollable + rescan on fast sort path.
    with_executor(|ex| {
        let mut op = make_typed_sort_op(input.clone(), TypeId::INT8, false, false, None, true);
        assert!(op.read_both_ways());
        let fwd = drain(&mut op, ex)?;
        assert_eq!(fwd, expected);

        let mut back = Vec::new();
        while let Some(r) = op.prev(ex)? {
            back.push(r);
        }
        back.reverse();
        assert_eq!(back, expected);

        op.rescan(ex, &[])?;
        assert_eq!(drain(&mut op, ex)?, expected);

        // Top-N still keeps best N in exact order.
        let mut top = make_typed_sort_op(input.clone(), TypeId::INT8, false, false, Some(3), false);
        assert_eq!(drain(&mut top, ex)?, expected[..3].to_vec());
        Ok(())
    })?;

    // Fallback checks: multi-column, text/collation, non-InputRef.
    let int_key = SortKeyRt::from_spec(&pgarbor_plan::plan::SortKeySpec {
        expr: BoundExpr::input_ref(0, TypeId::INT4),
        descending: false,
        nulls_first: false,
        collation: 0,
        using_op: None,
    });
    let mut two = vec![vec![Datum::Int4(2), Datum::Int4(1)], vec![Datum::Int4(1), Datum::Int4(2)]];
    assert!(!try_fast_scalar_sort(&[int_key.clone(), int_key.clone()], &mut two));

    let mut text_key = int_key.clone();
    text_key.ty = TypeId::TEXT;
    let mut txt = vec![vec![Datum::Text("b".into())], vec![Datum::Text("a".into())]];
    assert!(!try_fast_scalar_sort(&[text_key], &mut txt));

    let mut coll_key = int_key.clone();
    coll_key.collation = 100;
    assert!(!try_fast_scalar_sort(&[coll_key], &mut two));

    let mut const_key = int_key;
    const_key.expr = BoundExpr::constant(Datum::Int4(1), TypeId::INT4);
    assert!(!try_fast_scalar_sort(&[const_key], &mut two));

    Ok(())
}
