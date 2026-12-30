use std::cmp::Ordering;
use std::collections::VecDeque;

use pgarbor_common::Result;
use pgarbor_plan::plan::{JoinType, MergeKey};
use pgarbor_sql::ir::{BoolOp, BoundExpr, ExprKind};
use pgarbor_types::{Datum, TypeId};

use super::super::{FastIntKey, FastState, MergeJoinOp, ProjSlot};
use super::{drain, flag_row, int_row, src, with_executor};
use crate::runtime::{Row, RowSource};

struct MergeTestOpts {
    l_ty: TypeId,
    r_ty: TypeId,
    descending: bool,
    nulls_first: bool,
    qual: Option<BoundExpr>,
    use_fast: bool,
    proj: Option<Vec<ProjSlot>>,
}

impl MergeTestOpts {
    fn int4(use_fast: bool) -> Self {
        Self {
            l_ty: TypeId::INT4,
            r_ty: TypeId::INT4,
            descending: false,
            nulls_first: false,
            qual: None,
            use_fast,
            proj: None,
        }
    }
}

fn custom_merge_op(join: JoinType, left: Vec<Row>, right: Vec<Row>, opts: MergeTestOpts) -> MergeJoinOp {
    let MergeTestOpts { l_ty, r_ty, descending, nulls_first, qual, use_fast, proj } = opts;
    let lk = vec![MergeKey { expr: BoundExpr::input_ref(0, l_ty), descending, nulls_first }];
    let rk = vec![MergeKey { expr: BoundExpr::input_ref(0, r_ty), descending, nulls_first }];
    let fast_int = if use_fast { FastIntKey::compile(&lk, &rk) } else { None };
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
        proj,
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

fn sort_key_rows(mut rows: Vec<Row>, descending: bool, nulls_first: bool) -> Vec<Row> {
    rows.sort_by(|a, b| {
        let ka = match a[0] {
            Datum::Null => None,
            Datum::Int2(v) => Some(i64::from(v)),
            Datum::Int4(v) => Some(i64::from(v)),
            Datum::Int8(v) => Some(v),
            _ => None,
        };
        let kb = match b[0] {
            Datum::Null => None,
            Datum::Int2(v) => Some(i64::from(v)),
            Datum::Int4(v) => Some(i64::from(v)),
            Datum::Int8(v) => Some(v),
            _ => None,
        };
        match (ka, kb) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => if nulls_first { Ordering::Less } else { Ordering::Greater },
            (Some(_), None) => if nulls_first { Ordering::Greater } else { Ordering::Less },
            (Some(x), Some(y)) => {
                let o = x.cmp(&y);
                if descending { o.reverse() } else { o }
            }
        }
    });
    rows
}

#[test]
fn fast_int_merge_matches_reference_all_joins_directions_and_nulls() -> Result<()> {
    let base_left = vec![
        flag_row(None, true),
        flag_row(Some(0), false),
        flag_row(Some(1), true),
        flag_row(Some(1), false),
        flag_row(Some(2), false),
        flag_row(Some(4), true),
        flag_row(Some(4), true),
        flag_row(Some(6), false),
        flag_row(None, false),
    ];
    let base_right = vec![
        flag_row(None, false),
        flag_row(Some(-1), true),
        flag_row(Some(1), true),
        flag_row(Some(1), false),
        flag_row(Some(2), false),
        flag_row(Some(3), true),
        flag_row(Some(4), true),
        flag_row(Some(4), false),
        flag_row(Some(5), true),
        flag_row(None, true),
    ];
    let join_types = [
        JoinType::Inner,
        JoinType::Left,
        JoinType::Right,
        JoinType::Full,
        JoinType::Semi,
        JoinType::Anti,
        JoinType::RightAnti,
    ];
    // Residual qual checks right.flag (slot 3).
    let qual_opts = [None, Some(BoundExpr::input_ref(3, TypeId::BOOL))];

    with_executor(|ex| {
        for &jt in &join_types {
            for desc in [false, true] {
                for nf in [false, true] {
                    let left = sort_key_rows(base_left.clone(), desc, nf);
                    let right = sort_key_rows(base_right.clone(), desc, nf);
                    for qual in &qual_opts {
                        let mut ref_op = custom_merge_op(
                            jt,
                            left.clone(),
                            right.clone(),
                            MergeTestOpts { descending: desc, nulls_first: nf, qual: qual.clone(), ..MergeTestOpts::int4(false) },
                        );
                        let mut fast_op = custom_merge_op(
                            jt,
                            left.clone(),
                            right.clone(),
                            MergeTestOpts { descending: desc, nulls_first: nf, qual: qual.clone(), ..MergeTestOpts::int4(true) },
                        );
                        assert!(fast_op.fast_int.is_some());
                        let want = drain(&mut ref_op, ex)?;
                        let got = drain(&mut fast_op, ex)?;
                        assert_eq!(got, want, "mismatch jt={jt:?} desc={desc} nf={nf} qual={}", qual.is_some());
                        assert_eq!(
                            fast_op.scan_counters().removed_by_join_filter,
                            ref_op.scan_counters().removed_by_join_filter,
                            "removed mismatch jt={jt:?} desc={desc} nf={nf}"
                        );
                    }
                }
            }
        }
        // Edge cases: empty left, empty right, both empty.
        for (l, r) in [
            (Vec::new(), sort_key_rows(base_right.clone(), false, false)),
            (sort_key_rows(base_left.clone(), false, false), Vec::new()),
            (Vec::new(), Vec::new()),
        ] {
            for &jt in &join_types {
                let mut ref_op = custom_merge_op(jt, l.clone(), r.clone(), MergeTestOpts::int4(false));
                let mut fast_op = custom_merge_op(jt, l.clone(), r.clone(), MergeTestOpts::int4(true));
                assert_eq!(drain(&mut fast_op, ex)?, drain(&mut ref_op, ex)?, "empty edge jt={jt:?}");
            }
        }
        Ok(())
    })
}

#[test]
fn fast_int_merge_cross_type_int2_int4_int8_and_rescan() -> Result<()> {
    let l_int2 = vec![
        vec![Datum::Int2(-5), Datum::Int4(1)],
        vec![Datum::Int2(1), Datum::Int4(2)],
        vec![Datum::Int2(1), Datum::Int4(3)],
        vec![Datum::Null, Datum::Int4(4)],
    ];
    let r_int8 = vec![
        vec![Datum::Int8(i64::MIN), Datum::Int4(10)],
        vec![Datum::Int8(-5), Datum::Int4(11)],
        vec![Datum::Int8(1), Datum::Int4(12)],
        vec![Datum::Int8(1), Datum::Int4(13)],
        vec![Datum::Int8(i64::MAX), Datum::Int4(14)],
        vec![Datum::Null, Datum::Int4(15)],
    ];
    with_executor(|ex| {
        let mut ref_op = custom_merge_op(
            JoinType::Full,
            l_int2.clone(),
            r_int8.clone(),
            MergeTestOpts { l_ty: TypeId::INT2, r_ty: TypeId::INT8, ..MergeTestOpts::int4(false) },
        );
        let mut fast_op = custom_merge_op(
            JoinType::Full,
            l_int2,
            r_int8,
            MergeTestOpts { l_ty: TypeId::INT2, r_ty: TypeId::INT8, ..MergeTestOpts::int4(true) },
        );
        let want = drain(&mut ref_op, ex)?;
        let got1 = drain(&mut fast_op, ex)?;
        fast_op.rescan(ex, &[])?;
        let got2 = drain(&mut fast_op, ex)?;
        assert_eq!(got1, want);
        assert_eq!(got2, want);
        Ok(())
    })
}

#[test]
fn fast_int_merge_direct_projection_all_join_types() -> Result<()> {
    let left = vec![int_row(Some(1), 10), int_row(Some(1), 11), int_row(Some(3), 12), int_row(None, 13)];
    let right = vec![int_row(Some(1), 20), int_row(Some(1), 21), int_row(Some(2), 22), int_row(None, 23)];
    let proj_both = ProjSlot::compile(
        &[BoundExpr::input_ref(3, TypeId::INT4), BoundExpr::input_ref(1, TypeId::INT4)],
        2,
        2,
    )
    .expect("proj_both");
    assert_eq!(proj_both, vec![ProjSlot::FromInner(1), ProjSlot::FromOuter(1)]);
    assert!(ProjSlot::compile(&[BoundExpr::input_ref(4, TypeId::INT4)], 2, 2).is_none());
    assert!(ProjSlot::compile(&[BoundExpr::bool_const(true)], 2, 2).is_none());

    with_executor(|ex| {
        for jt in [JoinType::Inner, JoinType::Left, JoinType::Right, JoinType::Full] {
            let mut ref_op = custom_merge_op(jt, left.clone(), right.clone(), MergeTestOpts::int4(false));
            let want: Vec<Row> = drain(&mut ref_op, ex)?.into_iter().map(|r| vec![r[3].clone(), r[1].clone()]).collect();
            let mut fast_op = custom_merge_op(
                jt, left.clone(), right.clone(), MergeTestOpts { proj: Some(proj_both.clone()), ..MergeTestOpts::int4(true) },
            );
            assert_eq!(drain(&mut fast_op, ex)?, want, "proj mismatch {jt:?}");
        }
        let proj_outer = ProjSlot::compile(&[BoundExpr::input_ref(1, TypeId::INT4)], 2, 2).expect("proj_outer");
        for jt in [JoinType::Semi, JoinType::Anti] {
            let mut ref_op = custom_merge_op(jt, left.clone(), right.clone(), MergeTestOpts::int4(false));
            let want: Vec<Row> = drain(&mut ref_op, ex)?.into_iter().map(|r| vec![r[1].clone()]).collect();
            let mut fast_op = custom_merge_op(
                jt, left.clone(), right.clone(), MergeTestOpts { proj: Some(proj_outer.clone()), ..MergeTestOpts::int4(true) },
            );
            assert_eq!(drain(&mut fast_op, ex)?, want, "proj mismatch {jt:?}");
        }
        let proj_inner = ProjSlot::compile(&[BoundExpr::input_ref(3, TypeId::INT4)], 2, 2).expect("proj_inner");
        let mut ref_ra = custom_merge_op(
            JoinType::RightAnti, left.clone(), right.clone(), MergeTestOpts::int4(false),
        );
        let want_ra: Vec<Row> = drain(&mut ref_ra, ex)?.into_iter().map(|r| vec![r[1].clone()]).collect();
        let mut fast_ra = custom_merge_op(
            JoinType::RightAnti, left, right, MergeTestOpts { proj: Some(proj_inner), ..MergeTestOpts::int4(true) },
        );
        assert_eq!(drain(&mut fast_ra, ex)?, want_ra, "proj mismatch RightAnti");
        Ok(())
    })
}

#[test]
fn right_semi_merge_join_fast_and_general_paths() -> Result<()> {
    // Unmatched left, unmatched right, duplicate keys, NULL keys, and trailing right rows.
    let left = vec![
        int_row(Some(1), 10),
        int_row(Some(1), 11),
        int_row(Some(3), 12),
        int_row(Some(5), 13),
        int_row(None, 14),
    ];
    let right = vec![
        int_row(Some(0), 100),
        int_row(Some(1), 101),
        int_row(Some(1), 102),
        int_row(Some(2), 103),
        int_row(Some(5), 104),
        int_row(Some(6), 105),
        int_row(None, 106),
    ];
    let want = vec![int_row(Some(1), 101), int_row(Some(1), 102), int_row(Some(5), 104)];
    with_executor(|ex| {
        let mut fast_op = custom_merge_op(
            JoinType::RightSemi, left.clone(), right.clone(), MergeTestOpts::int4(true),
        );
        let mut gen_op = custom_merge_op(
            JoinType::RightSemi, left.clone(), right.clone(), MergeTestOpts::int4(false),
        );
        assert_eq!(drain(&mut fast_op, ex)?, want);
        assert_eq!(drain(&mut gen_op, ex)?, want);
        fast_op.rescan(ex, &[])?;
        assert_eq!(drain(&mut fast_op, ex)?, want);

        // Residual qual: keep right row iff at least one matching left row has both flags true.
        // (1, true) matches (1, true) and (1, false) -> only right (1, true) matches;
        // (2, true) matches (2, false) -> dropped.
        let qual = BoundExpr::new(
            ExprKind::Bool(Box::new(pgarbor_sql::ir::BoolExpr {
                op: BoolOp::And,
                args: vec![
                    BoundExpr::input_ref(1, TypeId::BOOL),
                    BoundExpr::input_ref(3, TypeId::BOOL),
                ],
            })),
            TypeId::BOOL,
        );
        let q_left = vec![flag_row(Some(1), false), flag_row(Some(1), true), flag_row(Some(2), true)];
        let q_right = vec![flag_row(Some(1), false), flag_row(Some(1), true), flag_row(Some(1), true), flag_row(Some(2), false)];
        let want_q = vec![flag_row(Some(1), true), flag_row(Some(1), true)];
        let mut fast_q = custom_merge_op(
            JoinType::RightSemi, q_left.clone(), q_right.clone(), MergeTestOpts { qual: Some(qual.clone()), ..MergeTestOpts::int4(true) },
        );
        let mut gen_q = custom_merge_op(
            JoinType::RightSemi, q_left, q_right, MergeTestOpts { qual: Some(qual), ..MergeTestOpts::int4(false) },
        );
        assert_eq!(drain(&mut fast_q, ex)?, want_q);
        assert_eq!(drain(&mut gen_q, ex)?, want_q);

        // Direct projection for RightSemi emits projected inner row only.
        let proj_inner = ProjSlot::compile(&[BoundExpr::input_ref(3, TypeId::INT4)], 2, 2).expect("proj_inner");
        let mut fast_p = custom_merge_op(
            JoinType::RightSemi, left, right, MergeTestOpts { proj: Some(proj_inner), ..MergeTestOpts::int4(true) },
        );
        assert_eq!(
            drain(&mut fast_p, ex)?,
            vec![vec![Datum::Int4(101)], vec![Datum::Int4(102)], vec![Datum::Int4(104)]]
        );

        // Empty-left, empty-right, and both-empty edge cases for fast and general paths.
        let sample = vec![int_row(Some(1), 10), int_row(Some(2), 20)];
        for (l, r) in [
            (Vec::new(), sample.clone()),
            (sample, Vec::new()),
            (Vec::new(), Vec::new()),
        ] {
            let mut f = custom_merge_op(JoinType::RightSemi, l.clone(), r.clone(), MergeTestOpts::int4(true));
            let mut g = custom_merge_op(JoinType::RightSemi, l, r, MergeTestOpts::int4(false));
            assert!(drain(&mut f, ex)?.is_empty());
            assert!(drain(&mut g, ex)?.is_empty());
        }
        Ok(())
    })
}

#[test]
fn fast_int_key_rejects_ineligible_configs() {
    let mk = |col, ty, desc, nf| MergeKey { expr: BoundExpr::input_ref(col, ty), descending: desc, nulls_first: nf };
    assert!(FastIntKey::compile(&[mk(0, TypeId::INT4, false, false)], &[mk(0, TypeId::INT4, true, false)]).is_none());
    assert!(FastIntKey::compile(&[mk(0, TypeId::INT4, false, false)], &[mk(0, TypeId::INT4, false, true)]).is_none());
    assert!(FastIntKey::compile(&[mk(0, TypeId::FLOAT8, false, false)], &[mk(0, TypeId::FLOAT8, false, false)]).is_none());
    assert!(FastIntKey::compile(&[mk(0, TypeId::TEXT, false, false)], &[mk(0, TypeId::TEXT, false, false)]).is_none());
    assert!(FastIntKey::compile(
        &[mk(0, TypeId::INT4, false, false), mk(1, TypeId::INT4, false, false)],
        &[mk(0, TypeId::INT4, false, false), mk(1, TypeId::INT4, false, false)],
    ).is_none());
    assert!(FastIntKey::compile(&[mk(0, TypeId::INT2, true, true)], &[mk(1, TypeId::INT8, true, true)]).is_some());
}
