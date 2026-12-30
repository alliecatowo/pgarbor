use std::cell::Cell;

use pgarbor_types::context::IoConfig;
use pgarbor_types::TypeId;

use super::*;
use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::Runtime;

struct VecSource {
    rows: Vec<Row>,
    pos: usize,
}

impl RowSource for VecSource {
    fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
        match self.rows.get(self.pos) {
            Some(r) => {
                self.pos += 1;
                Ok(Some(r.clone()))
            }
            None => Ok(None),
        }
    }
    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.pos = 0;
        Ok(())
    }
}

fn src(rows: Vec<Row>) -> Box<dyn RowSource> {
    Box::new(VecSource { rows, pos: 0 })
}

fn int_row(k: Option<i32>, payload: i32) -> Row {
    vec![k.map_or(Datum::Null, Datum::Int4), Datum::Int4(payload)]
}

fn flag_row(k: Option<i32>, flag: bool) -> Row {
    vec![k.map_or(Datum::Null, Datum::Int4), Datum::Bool(flag)]
}

fn with_executor<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let mut txn = MemTxn::new();
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let guc = NoGuc;
    let services = NoServices;
    let rng = Cell::new(1u128);
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    f(&mut ex)
}

fn merge_op(join: JoinType, left: Vec<Row>, right: Vec<Row>, qual: Option<BoundExpr>) -> MergeJoinOp {
    let key = || vec![MergeKey { expr: BoundExpr::input_ref(0, TypeId::INT4), descending: false, nulls_first: false }];
    let lk = key();
    let rk = key();
    let fast_int = FastIntKey::compile(&lk, &rk);
    MergeJoinOp {
        join,
        left: src(left),
        right: src(right),
        left_keys: lk,
        right_keys: rk,
        qual,
        const_false_join: false,
        const_false_started: false,
        const_false_left: None,
        left_width: 2,
        right_width: 2,
        proj: None,
        fast_int,
        fast_track_matched: matches!(join, JoinType::Right | JoinType::Full | JoinType::RightSemi | JoinType::RightAnti),
        fast_group: Vec::new(),
        fast_group_matched: Vec::new(),
        fast_group_key: 0,
        fast_group_valid: false,
        fast_right_next: None,
        fast_state: FastState::NeedLeft,
        group: Vec::new(),
        group_keys: Vec::new(),
        group_valid: false,
        right_next: None,
        right_eof: false,
        left_eof: false,
        done: false,
        queue: VecDeque::new(),
        ticks: 0,
        removed: 0,
    }
}

fn drain(op: &mut MergeJoinOp, ex: &mut Executor) -> Result<Vec<Row>> {
    let mut out = Vec::new();
    while let Some(r) = op.next(ex)? {
        out.push(r);
    }
    Ok(out)
}

#[test]
fn concat_and_null_padding() {
    let r = concat_rows(&[Datum::Int4(1)], &[Datum::Null, Datum::Int4(2)]);
    assert_eq!(r, vec![Datum::Int4(1), Datum::Null, Datum::Int4(2)]);
    assert_eq!(null_row(2), vec![Datum::Null, Datum::Null]);
    assert!(null_row(0).is_empty());
}

#[test]
fn right_anti_emits_unmatched_right_including_null_keys() -> Result<()> {
    let left = vec![int_row(Some(1), 10), int_row(Some(2), 11), int_row(None, 12)];
    let right = vec![int_row(Some(1), 20), int_row(Some(1), 21), int_row(Some(3), 22), int_row(Some(4), 23), int_row(None, 24)];
    let mut op = merge_op(JoinType::RightAnti, left, right, None);
    let got = with_executor(|ex| drain(&mut op, ex))?;
    assert_eq!(got, vec![int_row(Some(3), 22), int_row(Some(4), 23), int_row(None, 24)]);
    Ok(())
}

#[test]
fn right_anti_residual_qual_and_edges() -> Result<()> {
    let qual = Some(BoundExpr::input_ref(1, TypeId::BOOL));
    let mut op = merge_op(
        JoinType::RightAnti,
        vec![flag_row(Some(1), false), flag_row(Some(1), false)],
        vec![flag_row(Some(1), true), flag_row(Some(1), false)],
        qual.clone(),
    );
    assert_eq!(with_executor(|ex| drain(&mut op, ex))?, vec![flag_row(Some(1), true), flag_row(Some(1), false)]);

    let mut op = merge_op(
        JoinType::RightAnti,
        vec![flag_row(Some(1), false), flag_row(Some(1), true)],
        vec![flag_row(Some(1), true), flag_row(Some(2), false)],
        qual,
    );
    assert_eq!(with_executor(|ex| drain(&mut op, ex))?, vec![flag_row(Some(2), false)]);

    let mut empty_left = merge_op(JoinType::RightAnti, Vec::new(), vec![int_row(Some(1), 20), int_row(None, 21)], None);
    assert_eq!(with_executor(|ex| drain(&mut empty_left, ex))?, vec![int_row(Some(1), 20), int_row(None, 21)]);

    let mut empty_right = merge_op(JoinType::RightAnti, vec![int_row(Some(1), 10)], Vec::new(), None);
    assert_eq!(with_executor(|ex| drain(&mut empty_right, ex))?, Vec::<Row>::new());

    let mut rescan_op = merge_op(
        JoinType::RightAnti,
        vec![int_row(Some(1), 10)],
        vec![int_row(Some(1), 20), int_row(Some(2), 21), int_row(None, 22)],
        None,
    );
    with_executor(|ex| {
        let first = drain(&mut rescan_op, ex)?;
        rescan_op.rescan(ex, &[])?;
        let second = drain(&mut rescan_op, ex)?;
        assert_eq!(first, second);
        assert_eq!(first, vec![int_row(Some(2), 21), int_row(None, 22)]);
        Ok(())
    })
}

fn const_false_op(left: Vec<Row>, right: Vec<Row>, qual: BoundExpr) -> MergeJoinOp {
    let const_false_join = is_const_false_qual(&qual);
    MergeJoinOp {
        join: JoinType::Full,
        left: src(left),
        right: src(right),
        left_keys: Vec::new(),
        right_keys: Vec::new(),
        qual: Some(qual),
        const_false_join,
        const_false_started: false,
        const_false_left: None,
        left_width: 2,
        right_width: 2,
        proj: None,
        fast_int: None,
        fast_track_matched: true,
        fast_group: Vec::new(),
        fast_group_matched: Vec::new(),
        fast_group_key: 0,
        fast_group_valid: false,
        fast_right_next: None,
        fast_state: FastState::NeedLeft,
        group: Vec::new(),
        group_keys: Vec::new(),
        group_valid: false,
        right_next: None,
        right_eof: false,
        left_eof: false,
        done: false,
        queue: VecDeque::new(),
        ticks: 0,
        removed: 0,
    }
}

#[test]
fn const_false_full_join_emits_right_before_left_with_zero_removed() -> Result<()> {
    use pgarbor_sql::ir::BoolExpr;

    let left = vec![int_row(Some(1), 10), int_row(Some(2), 20)];
    let right = vec![int_row(Some(100), 1), int_row(Some(200), 2)];
    let expected = vec![
        vec![Datum::Null, Datum::Null, Datum::Int4(100), Datum::Int4(1)],
        vec![Datum::Null, Datum::Null, Datum::Int4(200), Datum::Int4(2)],
        vec![Datum::Int4(1), Datum::Int4(10), Datum::Null, Datum::Null],
        vec![Datum::Int4(2), Datum::Int4(20), Datum::Null, Datum::Null],
    ];
    let and_false = BoundExpr::new(
        ExprKind::Bool(Box::new(BoolExpr {
            op: BoolOp::And,
            args: vec![BoundExpr::bool_const(true), BoundExpr::bool_const(false)],
        })),
        TypeId::BOOL,
    );
    for qual in [BoundExpr::bool_const(false), BoundExpr::constant(Datum::Null, TypeId::BOOL), and_false] {
        let mut op = const_false_op(left.clone(), right.clone(), qual);
        assert!(op.const_false_join);
        let got = with_executor(|ex| drain(&mut op, ex))?;
        assert_eq!(got, expected);
        assert_eq!(op.scan_counters().removed_by_join_filter, Some(0));
    }

    // Empty outer still emits all inner rows.
    let mut empty_left = const_false_op(Vec::new(), right.clone(), BoundExpr::bool_const(false));
    assert_eq!(
        with_executor(|ex| drain(&mut empty_left, ex))?,
        vec![
            vec![Datum::Null, Datum::Null, Datum::Int4(100), Datum::Int4(1)],
            vec![Datum::Null, Datum::Null, Datum::Int4(200), Datum::Int4(2)],
        ]
    );
    assert_eq!(empty_left.scan_counters().removed_by_join_filter, Some(0));

    // Empty inner still emits all outer rows.
    let mut empty_right = const_false_op(left.clone(), Vec::new(), BoundExpr::bool_const(false));
    assert_eq!(
        with_executor(|ex| drain(&mut empty_right, ex))?,
        vec![
            vec![Datum::Int4(1), Datum::Int4(10), Datum::Null, Datum::Null],
            vec![Datum::Int4(2), Datum::Int4(20), Datum::Null, Datum::Null],
        ]
    );

    // Both empty and rescan.
    let mut both_empty = const_false_op(Vec::new(), Vec::new(), BoundExpr::bool_const(false));
    assert_eq!(with_executor(|ex| drain(&mut both_empty, ex))?, Vec::<Row>::new());

    let mut rescan_op = const_false_op(left, right, BoundExpr::bool_const(false));
    with_executor(|ex| {
        let first = drain(&mut rescan_op, ex)?;
        rescan_op.rescan(ex, &[])?;
        let second = drain(&mut rescan_op, ex)?;
        assert_eq!(first, expected);
        assert_eq!(second, expected);
        assert_eq!(rescan_op.scan_counters().removed_by_join_filter, Some(0));
        Ok(())
    })
}

#[test]
fn right_outer_join_emits_nulls_last_after_matched_group() -> Result<()> {
    // Mirrors join.sql `J1_TBL RIGHT OUTER JOIN J2_TBL USING (i)` (ASC NULLS LAST):
    // trailing NULL right keys must not be emitted while collecting the equal group for key 5.
    let left = vec![
        int_row(Some(0), 0),
        int_row(Some(1), 4),
        int_row(Some(2), 3),
        int_row(Some(3), 2),
        int_row(Some(5), 0),
        int_row(None, 0),
    ];
    let right = vec![
        int_row(Some(1), -1),
        int_row(Some(2), 2),
        int_row(Some(2), 4),
        int_row(Some(3), -3),
        int_row(Some(5), -5),
        int_row(Some(5), -5),
        int_row(None, 100),
        int_row(None, 200),
    ];
    let mut op = merge_op(JoinType::Right, left, right, None);
    let got = with_executor(|ex| drain(&mut op, ex))?;
    let keys: Vec<(Option<i32>, Option<i32>)> = got
        .iter()
        .map(|r| {
            let l = match r[0] { Datum::Int4(v) => Some(v), _ => None };
            let rk = match r[2] { Datum::Int4(v) => Some(v), _ => None };
            (l, rk)
        })
        .collect();
    assert_eq!(
        keys,
        vec![
            (Some(1), Some(1)),
            (Some(2), Some(2)),
            (Some(2), Some(2)),
            (Some(3), Some(3)),
            (Some(5), Some(5)),
            (Some(5), Some(5)),
            (None, None),
            (None, None),
        ]
    );
    // Full join with NULLS LAST also emits unmatched left rows (6) before trailing right NULLs.
    let mut full_op = merge_op(
        JoinType::Full,
        vec![int_row(Some(5), 1), int_row(Some(6), 2), int_row(None, 3)],
        vec![int_row(Some(5), 10), int_row(None, 20)],
        None,
    );
    let full_got = with_executor(|ex| drain(&mut full_op, ex))?;
    assert_eq!(
        full_got,
        vec![
            vec![Datum::Int4(5), Datum::Int4(1), Datum::Int4(5), Datum::Int4(10)],
            vec![Datum::Int4(6), Datum::Int4(2), Datum::Null, Datum::Null],
            vec![Datum::Null, Datum::Int4(3), Datum::Null, Datum::Null],
            vec![Datum::Null, Datum::Null, Datum::Null, Datum::Int4(20)],
        ]
    );
    // With NULLS FIRST, leading right NULLs are emitted before matched non-NULL keys.
    let nf_key = || vec![MergeKey { expr: BoundExpr::input_ref(0, TypeId::INT4), descending: false, nulls_first: true }];
    let nf_lk = nf_key();
    let nf_rk = nf_key();
    let nf_fast = FastIntKey::compile(&nf_lk, &nf_rk);
    let mut nf_op = MergeJoinOp {
        join: JoinType::Right,
        left: src(vec![int_row(Some(1), 1)]),
        right: src(vec![int_row(None, 99), int_row(Some(1), 10)]),
        left_keys: nf_lk,
        right_keys: nf_rk,
        qual: None,
        const_false_join: false,
        const_false_started: false,
        const_false_left: None,
        left_width: 2,
        right_width: 2,
        proj: None,
        fast_int: nf_fast,
        fast_track_matched: true,
        fast_group: Vec::new(),
        fast_group_matched: Vec::new(),
        fast_group_key: 0,
        fast_group_valid: false,
        fast_right_next: None,
        fast_state: FastState::NeedLeft,
        group: Vec::new(),
        group_keys: Vec::new(),
        group_valid: false,
        right_next: None,
        right_eof: false,
        left_eof: false,
        done: false,
        queue: VecDeque::new(),
        ticks: 0,
        removed: 0,
    };
    let nf_got = with_executor(|ex| drain(&mut nf_op, ex))?;
    assert_eq!(
        nf_got,
        vec![
            vec![Datum::Null, Datum::Null, Datum::Null, Datum::Int4(99)],
            vec![Datum::Int4(1), Datum::Int4(1), Datum::Int4(1), Datum::Int4(10)],
        ]
    );
    Ok(())
}

#[path = "node_mergejoin_tests_fast.rs"]
mod tests_fast;
