use super::*;
use crate::context::{PlanContext, PlanOptions};
use crate::logical::{LogicalJoin, LogicalScan, ScanSource};
use crate::plan::OutCol;
use pgarbor_catalog::testing;
use pgarbor_sql::ir::{NullTest, OpExpr};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::TypeId;

fn col(rt: u32, attnum: i16) -> BoundExpr {
    BoundExpr::column(0, rt, attnum, TypeId::INT4)
}

fn int(v: i32) -> BoundExpr {
    BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
}

fn opref(name: &str, strict: bool, volatility: Volatility) -> OpRef {
    OpRef {
        op: 96,
        proc: 65,
        name: name.to_string(),
        volatility,
        strict,
        collation: 0,
    }
}

fn bin_with(op: OpRef, l: BoundExpr, r: BoundExpr) -> BoundExpr {
    BoundExpr {
        kind: ExprKind::Op(Box::new(OpExpr {
            op,
            args: vec![l, r],
        })),
        ty: TypeId::BOOL,
        collation: 0,
    }
}

fn bin(name: &str, l: BoundExpr, r: BoundExpr) -> BoundExpr {
    bin_with(opref(name, true, Volatility::Immutable), l, r)
}

fn scan(rt: u32) -> LogicalPlan {
    let out = (1..=3)
        .map(|i| OutCol {
            name: format!("c{i}"),
            ty: TypeId::INT4,
        })
        .collect::<Vec<_>>();
    LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: rt,
            source: ScanSource::Values { rows: Vec::new() },
            quals: Vec::new(),
            with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
        })),
        vars: vec![col(rt, 1), col(rt, 2), col(rt, 3)],
        out,
        rels: vec![rt],
        level: 0,
    }
}

fn join(jt: JoinType, l: LogicalPlan, r: LogicalPlan, quals: Vec<BoundExpr>) -> LogicalPlan {
    let mut vars = l.vars.clone();
    vars.extend(r.vars.iter().cloned());
    let mut out = l.out.clone();
    out.extend(r.out.iter().cloned());
    let mut rels = l.rels.clone();
    rels.extend(r.rels.iter().copied());
    rels.sort_unstable();
    LogicalPlan {
        node: LogicalNode::Join(Box::new(LogicalJoin {
            join_type: jt,
            left: l,
            right: r,
            quals,
            lateral: false,
            above: None,
            from_list: None,
        })),
        vars,
        out,
        rels,
        level: 0,
    }
}

/// Standard fixture: t (rt 1: a, b, c) and u (rt 2: a, b, c) joined on t.a = u.a.
fn t_join_u(jt: JoinType) -> LogicalPlan {
    join(jt, scan(1), scan(2), vec![bin("=", col(1, 1), col(2, 1))])
}

fn run_push(plan: LogicalPlan, quals: Vec<BoundExpr>) -> Result<LogicalPlan> {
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
    let mut st = PlannerState::new(&ctx);
    push_down_quals(&mut st, plan, quals)
}

fn run_derive(quals: &[BoundExpr]) -> Result<Vec<BoundExpr>> {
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
    let mut st = PlannerState::new(&ctx);
    derive_constant_quals(&mut st, quals)
}

fn join_of(p: &LogicalPlan) -> &LogicalJoin {
    match &p.node {
        LogicalNode::Join(j) => &**j,
        _ => unreachable!("test expects a join at this node"),
    }
}

fn scan_quals(p: &LogicalPlan) -> Vec<BoundExpr> {
    match &p.node {
        LogicalNode::Scan(s) => s.quals.clone(),
        _ => unreachable!("test expects a scan at this node"),
    }
}

#[test]
fn where_on_one_side_of_inner_join_pushes_to_scan() -> Result<()> {
    let q = bin("=", col(1, 2), int(1));
    let out = run_push(t_join_u(JoinType::Inner), vec![q.clone()])?;
    let j = join_of(&out);
    assert_eq!(j.join_type, JoinType::Inner);
    assert_eq!(j.quals, vec![bin("=", col(1, 1), col(2, 1))]);
    assert_eq!(scan_quals(&j.left), vec![q]);
    assert!(scan_quals(&j.right).is_empty());
    Ok(())
}

#[test]
fn where_across_inner_join_becomes_join_qual() -> Result<()> {
    let q = bin(">", col(1, 2), col(2, 2));
    let out = run_push(t_join_u(JoinType::Inner), vec![q.clone()])?;
    let j = join_of(&out);
    assert_eq!(j.quals.len(), 2);
    assert!(j.quals.contains(&q));
    Ok(())
}

#[test]
fn left_join_where_on_nullable_side_reduces_to_inner_and_pushes() -> Result<()> {
    let q = bin(">", col(2, 3), int(5));
    let out = run_push(t_join_u(JoinType::Left), vec![q.clone()])?;
    let j = join_of(&out);
    assert_eq!(j.join_type, JoinType::Inner);
    assert_eq!(scan_quals(&j.right), vec![q]);
    Ok(())
}

#[test]
fn left_join_where_is_null_stays_above_the_join() -> Result<()> {
    let q = BoundExpr {
        kind: ExprKind::NullTest(Box::new(NullTest {
            arg: col(2, 3),
            is_null: true,
            row_semantics: false,
        })),
        ty: TypeId::BOOL,
        collation: 0,
    };
    let out = run_push(t_join_u(JoinType::Left), vec![q.clone()])?;
    let filter = match &out.node {
        LogicalNode::Filter(f) => f,
        _ => unreachable!("IS NULL qual must stay above the LEFT join"),
    };
    assert_eq!(filter.quals, vec![q]);
    let j = join_of(&filter.input);
    assert_eq!(j.join_type, JoinType::Left);
    assert!(scan_quals(&j.right).is_empty());
    Ok(())
}

#[test]
fn left_join_on_qual_on_nullable_side_pushes_into_right() -> Result<()> {
    let on_nullable = bin(">", col(2, 3), int(5));
    let plan = join(
        JoinType::Left,
        scan(1),
        scan(2),
        vec![bin("=", col(1, 1), col(2, 1)), on_nullable.clone()],
    );
    let out = run_push(plan, Vec::new())?;
    let j = join_of(&out);
    assert_eq!(j.join_type, JoinType::Left);
    assert_eq!(j.quals, vec![bin("=", col(1, 1), col(2, 1))]);
    assert_eq!(scan_quals(&j.right), vec![on_nullable]);
    Ok(())
}

#[test]
fn left_join_on_qual_on_preserved_side_stays_in_join() -> Result<()> {
    let on_preserved = bin("=", col(1, 1), int(5));
    let plan = join(
        JoinType::Left,
        scan(1),
        scan(2),
        vec![on_preserved.clone(), bin("=", col(1, 1), col(2, 1))],
    );
    let out = run_push(plan, Vec::new())?;
    let j = join_of(&out);
    assert_eq!(j.join_type, JoinType::Left);
    assert!(j.quals.contains(&on_preserved));
    assert_eq!(j.quals.len(), 2);
    assert!(scan_quals(&j.left).is_empty());
    assert!(scan_quals(&j.right).is_empty());
    Ok(())
}

#[test]
fn full_join_keeps_non_strict_where_quals_above() -> Result<()> {
    // IS NULL is not null-rejecting, so the FULL join is not reduced and nothing crosses it.
    let q = BoundExpr {
        kind: ExprKind::NullTest(Box::new(NullTest {
            arg: col(2, 3),
            is_null: true,
            row_semantics: false,
        })),
        ty: TypeId::BOOL,
        collation: 0,
    };
    let out = run_push(t_join_u(JoinType::Full), vec![q.clone()])?;
    let filter = match &out.node {
        LogicalNode::Filter(f) => f,
        _ => unreachable!("WHERE qual must stay above the FULL join"),
    };
    assert_eq!(filter.quals, vec![q]);
    assert_eq!(join_of(&filter.input).join_type, JoinType::Full);
    Ok(())
}

#[test]
fn full_join_strict_where_on_left_reduces_to_left() -> Result<()> {
    // A strict qual on the left side rejects the left-NULL rows, leaving a LEFT join.
    let q = bin("=", col(1, 2), int(1));
    let out = run_push(t_join_u(JoinType::Full), vec![q.clone()])?;
    let j = join_of(&out);
    assert_eq!(j.join_type, JoinType::Left);
    assert_eq!(scan_quals(&j.left), vec![q]);
    Ok(())
}

#[test]
fn constant_qual_stays_at_top() -> Result<()> {
    let q = BoundExpr::bool_const(true);
    let out = run_push(t_join_u(JoinType::Inner), vec![q.clone()])?;
    let filter = match &out.node {
        LogicalNode::Filter(f) => f,
        _ => unreachable!("constant qual stays at the top"),
    };
    assert_eq!(filter.quals, vec![q]);
    Ok(())
}

#[test]
fn constant_is_propagated_across_join_equality() -> Result<()> {
    let q = bin("=", col(1, 1), int(5));
    let out = run_push(t_join_u(JoinType::Inner), vec![q.clone()])?;
    let j = join_of(&out);
    assert_eq!(scan_quals(&j.left), vec![q]);
    assert_eq!(scan_quals(&j.right), vec![bin("=", col(2, 1), int(5))]);
    Ok(())
}

#[test]
fn derive_constant_quals_transitively() -> Result<()> {
    // a = b, b = c, c = 7 derive a = 7 and b = 7 (original quals are not returned).
    let quals = vec![
        bin("=", col(1, 1), col(2, 1)),
        bin("=", col(2, 1), col(3, 1)),
        bin("=", col(3, 1), int(7)),
    ];
    let derived = run_derive(&quals)?;
    assert!(derived.contains(&bin("=", col(1, 1), int(7))));
    assert!(derived.contains(&bin("=", col(2, 1), int(7))));
    assert!(!derived.contains(&bin("=", col(3, 1), int(7))));
    Ok(())
}

#[test]
fn volatile_qual_is_not_pushed_below_join() -> Result<()> {
    let vol = bin_with(opref(">", true, Volatility::Volatile), col(1, 2), int(0));
    let out = run_push(t_join_u(JoinType::Inner), vec![vol.clone()])?;
    let j = join_of(&out);
    assert!(scan_quals(&j.left).is_empty());
    assert!(scan_quals(&j.right).is_empty());
    assert!(j.quals.contains(&vol));
    Ok(())
}

#[test]
fn strictness_rules() {
    let rels = [2u32];
    assert!(is_strict_for_rels(&bin("=", col(2, 3), int(1)), &rels).unwrap_or(false));
    assert!(!is_strict_for_rels(
        &bin_with(opref("=", false, Volatility::Immutable), col(2, 3), int(1)),
        &rels
    )
    .unwrap_or(true));
    assert!(!is_strict_for_rels(&bin("=", col(1, 3), int(1)), &rels).unwrap_or(true));

    let is_null = BoundExpr {
        kind: ExprKind::NullTest(Box::new(NullTest {
            arg: col(2, 3),
            is_null: true,
            row_semantics: false,
        })),
        ty: TypeId::BOOL,
        collation: 0,
    };
    assert!(!is_strict_for_rels(&is_null, &rels).unwrap_or(true));
    let is_not_null = BoundExpr {
        kind: ExprKind::NullTest(Box::new(NullTest {
            arg: col(2, 3),
            is_null: false,
            row_semantics: false,
        })),
        ty: TypeId::BOOL,
        collation: 0,
    };
    assert!(is_strict_for_rels(&is_not_null, &rels).unwrap_or(false));

    let coalesce = BoundExpr {
        kind: ExprKind::Coalesce(vec![col(2, 3), int(0)]),
        ty: TypeId::INT4,
        collation: 0,
    };
    let coalesce_pred = bin("=", coalesce, int(0));
    assert!(!is_strict_for_rels(&coalesce_pred, &rels).unwrap_or(true));

    let or = BoundExpr::or_all(vec![
        bin("=", col(2, 3), int(1)),
        bin("=", col(1, 1), int(1)),
    ]);
    assert!(!is_strict_for_rels(&or, &rels).unwrap_or(true));
    let and = BoundExpr::and_all(vec![
        bin("=", col(2, 3), int(1)),
        bin("=", col(1, 1), int(1)),
    ]);
    assert!(is_strict_for_rels(&and, &rels).unwrap_or(false));

    let not = BoundExpr::not(bin("=", col(2, 3), int(1)));
    assert!(is_strict_for_rels(&not, &rels).unwrap_or(false));
}

#[test]
fn derive_constant_quals_respects_rls_leakproof() -> Result<()> {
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
    let non_leakproof_eq = OpRef {
        op: FIRST_NORMAL_OID + 1,
        proc: FIRST_NORMAL_OID + 1,
        name: "=".to_string(),
        volatility: Volatility::Immutable,
        strict: true,
        collation: 0,
    };
    let join_eq = bin("=", col(1, 1), col(2, 1));
    let const_eq = bin_with(non_leakproof_eq, col(1, 1), int(43));

    // Without RLS, the non-leakproof equality propagates across the join equality.
    let mut st_open = PlannerState::new(&ctx);
    let derived_open = derive_constant_quals(&mut st_open, &[join_eq.clone(), const_eq.clone()])?;
    assert!(derived_open.iter().any(|q| matches!(&q.kind, ExprKind::Op(o) if o.args[0] == col(2, 1) && o.args[1] == int(43))));

    // With `st.row_secured = true`, the non-leakproof clause is excluded.
    let mut st_rls = PlannerState::new(&ctx);
    st_rls.row_secured = true;
    let derived_rls = derive_constant_quals(&mut st_rls, &[join_eq.clone(), const_eq.clone()])?;
    assert!(derived_rls.is_empty());

    // Policies on a scan inside `plan` also suppress non-leakproof propagation even if `st.row_secured` is false.
    let mut plan = t_join_u(JoinType::Inner);
    if let LogicalNode::Join(j) = &mut plan.node {
        if let LogicalNode::Scan(s) = &mut j.right.node {
            s.policies.push(crate::logical::Policy {
                level: 0,
                qual: bin("<", col(2, 2), int(5)),
                merged: false,
            });
        }
    }
    let mut st_scan_rls = PlannerState::new(&ctx);
    let out = push_down_quals(&mut st_scan_rls, plan, vec![const_eq])?;
    let j = join_of(&out);
    assert!(scan_quals(&j.right).is_empty());
    assert!(j.quals.contains(&join_eq));
    Ok(())
}

#[test]
fn left_join_on_qual_over_nested_left_join_delays_for_oj_identity_3() -> Result<()> {
    // t1 LJ (t2 LJ t3 ON t2.f1 > 0) ON t2.f1 > 1: keep t2.f1 > 1 on the outer LEFT JOIN so
    // `optimizer/initsplan.rs` can commute via outer-join identity 3 (`join:2561`).
    let p23 = bin(">", col(2, 1), int(0));
    let p12 = bin(">", col(2, 1), int(1));
    let inner = join(JoinType::Left, scan(2), scan(3), vec![p23.clone()]);
    let outer = join(JoinType::Left, scan(1), inner, vec![p12.clone()]);
    let out = run_push(outer, Vec::new())?;
    let j = join_of(&out);
    assert_eq!(j.join_type, JoinType::Left);
    assert!(j.quals.contains(&p12), "expected outer ON qual kept for OJ identity 3: {:?}", j.quals);
    let inner_j = join_of(&j.right);
    assert!(scan_quals(&inner_j.left).is_empty(), "t2 must not receive t2.f1 > 1 prematurely");
    Ok(())
}

#[test]
fn distribute_pushes_safe_qual_through_project_for_subselect_1883() -> Result<()> {
    // `build::compute_group_keys` wraps the scan in a `LogicalProject`; safe non-volatile quals
    // must push through into the scan so stable calls run in both Filter and Output.
    let s = scan(1);
    let stable_call = BoundExpr::new(
        ExprKind::FuncCall(Box::new(pgarbor_sql::ir::FuncCallExpr {
            func: FIRST_NORMAL_OID + 1,
            name: "tattle".into(),
            args: vec![int(3), col(1, 2)],
            variadic: false,
            retset: false,
            volatility: Volatility::Stable,
            strict: false,
            is_cast_call: false,
            sql_extract: false,
            sql_normalize: false,
            sql_at_time_zone: false,
            sql_at_local: false,
            input_collation: 0,
            packed_arg: false,
            identity_next: false,
            written_args: None,
        })),
        TypeId::BOOL,
    );
    let volatile_call = BoundExpr::new(
        ExprKind::FuncCall(Box::new(pgarbor_sql::ir::FuncCallExpr {
            func: FIRST_NORMAL_OID + 2,
            name: "tattle_v".into(),
            args: vec![int(3), col(1, 2)],
            variadic: false,
            retset: false,
            volatility: Volatility::Volatile,
            strict: false,
            is_cast_call: false,
            sql_extract: false,
            sql_normalize: false,
            sql_at_time_zone: false,
            sql_at_local: false,
            input_collation: 0,
            packed_arg: false,
            identity_next: false,
            written_args: None,
        })),
        TypeId::BOOL,
    );
    let proj = LogicalPlan {
        node: LogicalNode::Project(Box::new(crate::logical::LogicalProject {
            input: s,
            exprs: vec![stable_call.clone(), col(1, 1), col(1, 2)],
            n_visible: 3,
            has_srf: false,
        })),
        vars: vec![stable_call.clone(), col(1, 1), col(1, 2)],
        out: vec![
            OutCol { name: "v".into(), ty: TypeId::BOOL },
            OutCol { name: "c1".into(), ty: TypeId::INT4 },
            OutCol { name: "c2".into(), ty: TypeId::INT4 },
        ],
        rels: vec![1],
        level: 0,
    };
    let out = run_push(proj, vec![stable_call.clone(), volatile_call.clone()])?;
    let LogicalNode::Filter(f) = &out.node else {
        return Err(pgarbor_common::PgError::internal("expected volatile qual kept above Project"));
    };
    assert_eq!(f.quals, vec![volatile_call]);
    let LogicalNode::Project(p) = &f.input.node else {
        return Err(pgarbor_common::PgError::internal("expected Project under Filter"));
    };
    assert_eq!(scan_quals(&p.input), vec![stable_call]);
    Ok(())
}

#[test]
fn push_down_expands_subquery_pseudoconstant_join_qual() -> Result<()> {
    let now_call = BoundExpr::new(
        ExprKind::FuncCall(Box::new(pgarbor_sql::ir::FuncCallExpr {
            func: 1299,
            name: "now".into(),
            args: Vec::new(),
            variadic: false,
            retset: false,
            volatility: Volatility::Stable,
            strict: false,
            is_cast_call: false,
            sql_extract: false,
            sql_normalize: false,
            sql_at_time_zone: false,
            sql_at_local: false,
            input_collation: 0,
            packed_arg: false,
            identity_next: false,
            written_args: None,
        })),
        TypeId::TIMESTAMPTZ,
    );
    let sub_scan = |rt: u32| {
        let inner = scan(1);
        let proj = LogicalPlan {
            node: LogicalNode::Project(Box::new(crate::logical::LogicalProject {
                input: inner,
                exprs: vec![col(1, 1), now_call.clone()],
                n_visible: 2,
                has_srf: false,
            })),
            vars: vec![col(1, 1), now_call.clone()],
            out: vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "n".into(), ty: TypeId::TIMESTAMPTZ }],
            rels: vec![1],
            level: rt,
        };
        LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: rt,
                source: ScanSource::Subquery(proj),
                quals: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                policies: Vec::new(),
                reads: None,
            })),
            vars: vec![col(rt, 1), BoundExpr::column(0, rt, 2, TypeId::TIMESTAMPTZ)],
            out: vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "n".into(), ty: TypeId::TIMESTAMPTZ }],
            rels: vec![rt],
            level: 0,
        }
    };
    let plan = join(JoinType::Inner, sub_scan(1), sub_scan(2), Vec::new());
    let eq = bin(
        "=",
        BoundExpr::column(0, 1, 2, TypeId::TIMESTAMPTZ),
        BoundExpr::column(0, 2, 2, TypeId::TIMESTAMPTZ),
    );
    let out = run_push(plan, vec![eq])?;
    let LogicalNode::Filter(f) = &out.node else {
        return Err(pgarbor_common::PgError::internal("expected top gate Filter for now() = now()"));
    };
    assert_eq!(f.quals, vec![bin("=", now_call.clone(), now_call)]);
    assert!(join_of(&f.input).quals.is_empty());
    Ok(())
}
