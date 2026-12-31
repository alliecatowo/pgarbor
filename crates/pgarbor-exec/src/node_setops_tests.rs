use super::*;
use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::Runtime;
use pgarbor_types::context::IoConfig;
use std::cell::Cell;

/// Rows served from memory (stands in for a child operator).
struct VecSource {
    rows: Vec<Row>,
    pos: usize,
}

impl RowSource for VecSource {
    fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
        if self.pos < self.rows.len() {
            self.pos += 1;
            Ok(Some(self.rows[self.pos - 1].clone()))
        } else {
            Ok(None)
        }
    }
    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.pos = 0;
        Ok(())
    }
}

fn ints(vals: &[i32]) -> Vec<Row> {
    vals.iter().map(|v| vec![Datum::Int4(*v)]).collect()
}

fn to_ints(rows: &[Row]) -> Vec<i32> {
    rows.iter()
        .map(|r| match &r[0] {
            Datum::Int4(v) => *v,
            _ => panic!("test expects int4 values"),
        })
        .collect()
}

fn key1() -> KeySpec {
    KeySpec { types: vec![TypeId::INT4], collations: Vec::new(), slots: vec![0] }
}

fn setop(cmd: SetOpCmd, left: Vec<Row>, right: Vec<Row>) -> SetOpOp {
    SetOpOp {
        cmd,
        left: Box::new(VecSource { rows: left, pos: 0 }),
        right: Box::new(VecSource { rows: right, pos: 0 }),
        key: key1(),
        index: HashMap::new(),
        groups: VecDeque::new(),
        filled: false,
        pending: 0,
        counter: 0,
    }
}

fn distinct(hashed: bool, input: Vec<Row>) -> DistinctOp {
    DistinctOp {
        hashed,
        input: Box::new(VecSource { rows: input, pos: 0 }),
        key: key1(),
        seen: HashSet::new(),
        groups: None,
        last: None,
        emitted: None,
        by_comparison: None,
        counter: 0,
        memory: None,
        key_cols: Vec::new(),
        hash_procs: None,
        expected: 0.0,
    }
}

fn drain(ex: &mut Executor, op: &mut dyn RowSource) -> Result<Vec<Row>> {
    let mut out = Vec::new();
    while let Some(r) = op.next(ex)? {
        out.push(r);
    }
    Ok(out)
}

/// Run `f` with a real executor over an in-memory transaction and bootstrapped catalog.
fn run_ex<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let cell = Cell::new(1u128);
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let g = NoGuc;
    let s = NoServices;
    let mut txn = MemTxn::new();
    let se = SessionEnv::new(env, IoConfig::default(), &g, &s, &cell, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    f(&mut ex)
}

#[test]
fn hashed_distinct_keeps_first_row_nulls_equal() -> Result<()> {
    let rows = vec![
        vec![Datum::Int4(1)],
        vec![Datum::Null],
        vec![Datum::Int4(1)],
        vec![Datum::Null],
        vec![Datum::Int4(2)],
    ];
    let got = run_ex(|ex| {
        let mut op = distinct(true, rows.clone());
        drain(ex, &mut op)
    })?;
    assert_eq!(got.len(), 3);
    assert_eq!(got[0], vec![Datum::Int4(1)]);
    assert_eq!(got[1], vec![Datum::Null]);
    assert_eq!(got[2], vec![Datum::Int4(2)]);
    Ok(())
}

#[test]
fn sorted_distinct_only_compares_adjacent_rows() -> Result<()> {
    // Sorted input: 1 1 2 2 2 3 -> 1 2 3. A repeat after a different key is emitted again,
    // which is the defined behavior of the sorted strategy on unsorted input.
    let got = run_ex(|ex| {
        let mut op = distinct(false, ints(&[1, 1, 2, 2, 2, 3]));
        drain(ex, &mut op)
    })?;
    assert_eq!(to_ints(&got), vec![1, 2, 3]);
    let got = run_ex(|ex| {
        let mut op = distinct(false, ints(&[1, 2, 1]));
        drain(ex, &mut op)
    })?;
    assert_eq!(to_ints(&got), vec![1, 2, 1]);
    Ok(())
}

#[test]
fn intersect_all_emits_min_counts() -> Result<()> {
    let got = run_ex(|ex| {
        let mut op = setop(SetOpCmd::IntersectAll, ints(&[1, 1, 1, 2, 3]), ints(&[1, 1, 2, 2]));
        drain(ex, &mut op)
    })?;
    assert_eq!(to_ints(&got), vec![1, 1, 2]);
    Ok(())
}

#[test]
fn except_all_emits_max_counts() -> Result<()> {
    let got = run_ex(|ex| {
        let mut op = setop(SetOpCmd::ExceptAll, ints(&[1, 1, 1, 2, 3]), ints(&[1, 2, 2, 4]));
        drain(ex, &mut op)
    })?;
    assert_eq!(to_ints(&got), vec![1, 1, 3]);
    Ok(())
}

#[test]
fn intersect_and_except_are_distinct_in_left_order() -> Result<()> {
    let got = run_ex(|ex| {
        let mut op = setop(SetOpCmd::Intersect, ints(&[3, 1, 3, 2, 1]), ints(&[1, 3, 3]));
        drain(ex, &mut op)
    })?;
    assert_eq!(to_ints(&got), vec![3, 1]);
    let got = run_ex(|ex| {
        let mut op = setop(SetOpCmd::Except, ints(&[3, 1, 3, 2, 1]), ints(&[1]));
        drain(ex, &mut op)
    })?;
    assert_eq!(to_ints(&got), vec![3, 2]);
    Ok(())
}

#[test]
fn setop_rescan_restarts_both_inputs() -> Result<()> {
    let got = run_ex(|ex| {
        let mut op = setop(SetOpCmd::IntersectAll, ints(&[1, 2]), ints(&[1, 2]));
        let first = drain(ex, &mut op)?;
        op.rescan(ex, &[])?;
        let second = drain(ex, &mut op)?;
        Ok((first, second))
    })?;
    assert_eq!(to_ints(&got.0), vec![1, 2]);
    assert_eq!(to_ints(&got.1), vec![1, 2]);
    Ok(())
}

#[test]
fn nondeterministic_collation_distinct_and_setops_keep_first_row() -> Result<()> {
    use pgarbor_catalog::ddl::ext_spec::{DefItem, DefVal, QName};
    let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let def = |name: &str, val: &str| DefItem {
        name: name.to_string(),
        value: Some(DefVal::Str(val.to_string())),
        pos: None,
        arg_pos: None,
    };
    let mut coll_oid = 0;
    let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
        coll_oid = t
            .create_collation(
                false,
                &QName::new(None, "ci"),
                None,
                &[def("provider", "icu"), def("locale", "und-u-ks-level2"), def("deterministic", "false")],
            )?
            .expect("ci collation");
        Ok(())
    })?;
    let text_rows = |xs: &[&str]| -> Vec<Row> { xs.iter().map(|s| vec![Datum::Text((*s).into())]).collect() };
    let key_ci = || KeySpec { types: vec![TypeId::TEXT], collations: vec![coll_oid], slots: vec![0] };
    let run = |f: &mut dyn FnMut(&mut Executor) -> Result<Vec<Row>>| -> Result<Vec<Row>> {
        let cell = Cell::new(1u128);
        let g = NoGuc;
        let s = NoServices;
        let mut txn = MemTxn::new();
        let se = SessionEnv::new(env.clone(), IoConfig::default(), &g, &s, &cell, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    };
    for hashed in [true, false] {
        let got = run(&mut |ex| {
            let mut op = DistinctOp {
                hashed,
                input: Box::new(VecSource { rows: text_rows(&["B", "b", ""]), pos: 0 }),
                key: key_ci(),
                seen: HashSet::new(),
                groups: None,
                last: None,
                emitted: None,
                by_comparison: None,
                counter: 0,
                memory: None,
                key_cols: Vec::new(),
                hash_procs: None,
                expected: 0.0,
            };
            drain(ex, &mut op)
        })?;
        assert_eq!(got, text_rows(&["B", ""]));
    }
    let inter = run(&mut |ex| {
        let mut op = SetOpOp {
            cmd: SetOpCmd::Intersect,
            left: Box::new(VecSource { rows: text_rows(&["b", "x"]), pos: 0 }),
            right: Box::new(VecSource { rows: text_rows(&["B"]), pos: 0 }),
            key: key_ci(),
            index: HashMap::new(),
            groups: VecDeque::new(),
            filled: false,
            pending: 0,
            counter: 0,
        };
        drain(ex, &mut op)
    })?;
    assert_eq!(inter, text_rows(&["b"]));
    let exc = run(&mut |ex| {
        let mut op = SetOpOp {
            cmd: SetOpCmd::Except,
            left: Box::new(VecSource { rows: text_rows(&["b", "x"]), pos: 0 }),
            right: Box::new(VecSource { rows: text_rows(&["B"]), pos: 0 }),
            key: key_ci(),
            index: HashMap::new(),
            groups: VecDeque::new(),
            filled: false,
            pending: 0,
            counter: 0,
        };
        drain(ex, &mut op)
    })?;
    assert_eq!(exc, text_rows(&["x"]));
    Ok(())
}
