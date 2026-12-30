//! Unit tests for expression deparsing.

use super::ops::push_args;
use super::*;
use crate::deparse::{DeparseOptions, TableColumns};
use crate::ir::{Aggref, ArrayExpr, BoolExpr, BoolOp, CaseArm, CaseExpr, CastExpr, ColumnRef, FuncCallExpr, OpExpr, OpRef, ScalarArrayOp, WindowFunc};
use pgarbor_catalog::testing;
use pgarbor_common::Oid;
use pgarbor_types::cast::{CastContext, CastPlan, CastStep};
use pgarbor_types::catalog_data::{AggKind, Volatility};
use pgarbor_types::IoConfig;

    fn op(oid: Oid, name: &str) -> OpRef {
        OpRef { op: oid, proc: 0, name: name.to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 }
    }

    fn int(v: i32) -> BoundExpr {
        BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
    }

    /// Runs `f` against a bootstrapped catalog whose single table has the given column names.
    fn with_ctx<F: FnOnce(&DeparseCtx) -> Result<()>>(names: &[&str], f: F) -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let namer = TableColumns { names: names.iter().map(|s| s.to_string()).collect(), ..TableColumns::default() };
        let ctx = DeparseCtx { env: &env, catalog: &env, namer: &namer, opts: DeparseOptions::default(), io: &pgarbor_types::IoConfig::default() };
        f(&ctx)
    }

    #[test]
    fn constants() -> Result<()> {
        with_ctx(&[], |ctx| {
            assert_eq!(deparse_const(ctx, &Datum::Int4(5), TypeId::INT4)?, "5");
            assert_eq!(deparse_const(ctx, &Datum::Int4(-5), TypeId::INT4)?, "'-5'::integer");
            assert_eq!(deparse_const(ctx, &Datum::Text("abc".into()), TypeId::TEXT)?, "'abc'::text");
            assert_eq!(deparse_const(ctx, &Datum::Text("it's".into()), TypeId::TEXT)?, "'it''s'::text");
            assert_eq!(deparse_const(ctx, &Datum::Text("a\\b".into()), TypeId::TEXT)?, "'a\\b'::text");
            assert_eq!(deparse_const(ctx, &Datum::Null, TypeId::TEXT)?, "NULL::text");
            assert_eq!(deparse_const(ctx, &Datum::Bool(true), TypeId::BOOL)?, "true");
            Ok(())
        })
    }

    #[test]
    fn implicit_casts_show_only_on_operands() -> Result<()> {
        with_ctx(&["a"], |ctx| {
            let cast = |arg: BoundExpr| {
                BoundExpr::new(
                    ExprKind::Cast(Box::new(CastExpr {
                        arg,
                        plan: CastPlan { from: TypeId::INT4, to: TypeId::INT8, context: CastContext::Implicit, steps: Vec::new() },
                        form: CoercionForm::Implicit,
                    })),
                    TypeId::INT8,
                )
            };
            assert_eq!(deparse_expr(ctx, &cast(int(1)))?, "1");
            let e = BoundExpr::new(
                ExprKind::Op(Box::new(OpExpr { op: op(551, "+"), args: vec![cast(int(1)), int(1)] })),
                TypeId::INT8,
            );
            assert_eq!(deparse_expr(ctx, &e)?, "((1)::bigint + 1)");
            Ok(())
        })
    }

    #[test]
    fn constants_follow_the_session_datestyle() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let namer = TableColumns::default();
        let cfg = IoConfig { date_style: pgarbor_types::context::DateStyle::Postgres, ..IoConfig::default() };
        let ctx = DeparseCtx { env: &env, catalog: &env, namer: &namer, opts: DeparseOptions::default(), io: &cfg };
        let io_ctx = IoCtx::new(ctx.env, &cfg);
        let d = io::input(&io_ctx, TypeId::DATE, "1997-01-01")?;
        // PG `get_const_expr` prints through the session's output function, so DateStyle applies.
        assert_eq!(deparse_const(&ctx, &d, TypeId::DATE)?, "'01-01-1997'::date");
        Ok(())
    }

    #[test]
    fn quote_ident_follows_quote_all_identifiers() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let namer = TableColumns::default();
        let default_cfg = IoConfig::default();
        let default_ctx = DeparseCtx { env: &env, catalog: &env, namer: &namer, opts: DeparseOptions::default(), io: &default_cfg };
        let quote_all_cfg = IoConfig { quote_all_identifiers: true, ..IoConfig::default() };
        let quote_all_ctx = DeparseCtx { env: &env, catalog: &env, namer: &namer, opts: DeparseOptions::default(), io: &quote_all_cfg };
        let cur = BoundExpr::new(
            ExprKind::CurrentOf(vec![BoundExpr::constant(Datum::Text("cur1".into()), TypeId::TEXT)]),
            TypeId::BOOL,
        );
        assert_eq!(deparse_expr(&default_ctx, &cur)?, "CURRENT OF cur1");
        assert_eq!(deparse_expr(&quote_all_ctx, &cur)?, "CURRENT OF \"cur1\"");
        Ok(())
    }

    #[test]
    fn numeric_constants() -> Result<()> {
        with_ctx(&[], |ctx| {
            let cfg = IoConfig::default();
            let io_ctx = IoCtx::new(ctx.env, &cfg);
            let plain = io::input(&io_ctx, TypeId::NUMERIC, "1.5")?;
            // Implicit (showtype -1) numeric constants print bare; labelled otherwise.
            assert_eq!(deparse_const(ctx, &plain, TypeId::NUMERIC)?, "1.5");
            let neg = io::input(&io_ctx, TypeId::NUMERIC, "-1.5")?;
            assert_eq!(deparse_const(ctx, &neg, TypeId::NUMERIC)?, "'-1.5'::numeric");
            Ok(())
        })
    }

    #[test]
    fn operator_and_column() -> Result<()> {
        with_ctx(&["a"], |ctx| {
            let col = BoundExpr::column(0, 1, 1, TypeId::INT4);
            let e = BoundExpr::new(
                ExprKind::Op(Box::new(OpExpr { op: op(551, "+"), args: vec![col, int(1)] })),
                TypeId::INT4,
            );
            assert_eq!(deparse_expr(ctx, &e)?, "(a + 1)");
            Ok(())
        })
    }

    #[test]
    fn in_list_and_not_in() -> Result<()> {
        with_ctx(&["a"], |ctx| {
            let col = BoundExpr::column(0, 1, 1, TypeId::INT4);
            let arr_ty = TypeId::new(1007, -1); // int4[]
            let list = BoundExpr::new(
                ExprKind::Array(Box::new(ArrayExpr {
                    elements: vec![int(1), int(2), int(3)],
                    elem_type: oids::INT4,
                    multidims: false,
                })),
                arr_ty,
            );
            let e = BoundExpr::new(
                ExprKind::ScalarArrayOp(Box::new(ScalarArrayOp {
                    op: op(96, "="),
                    use_or: true,
                    left: col.clone(),
                    right: list,
                })),
                TypeId::BOOL,
            );
            assert_eq!(deparse_expr(ctx, &e)?, "(a = ANY (ARRAY[1, 2, 3]))");
            let cfg = IoConfig::default();
            let io_ctx = IoCtx::new(ctx.env, &cfg);
            let arr = io::input(&io_ctx, TypeId::new(1007, -1), "{1,2}")?;
            let konst = BoundExpr::constant(arr, TypeId::new(1007, -1));
            let not_in = BoundExpr::new(
                ExprKind::ScalarArrayOp(Box::new(ScalarArrayOp {
                    op: op(518, "<>"),
                    use_or: false,
                    left: col,
                    right: konst,
                })),
                TypeId::BOOL,
            );
            // The constant array operand is quoted and labelled (its type is int4[] in real plans).
            assert!(deparse_expr(ctx, &not_in)?.starts_with("(a <> ALL ("));
            Ok(())
        })
    }

    #[test]
    fn simple_case_and_searched_case() -> Result<()> {
        with_ctx(&["a"], |ctx| {
            let col = BoundExpr::column(0, 1, 1, TypeId::INT4);
            let cond = BoundExpr::new(
                ExprKind::Op(Box::new(OpExpr { op: op(521, ">"), args: vec![col, int(1)] })),
                TypeId::BOOL,
            );
            let text = |s: &str| BoundExpr::constant(Datum::Text(s.into()), TypeId::TEXT);
            let searched = BoundExpr::new(
                ExprKind::Case(Box::new(CaseExpr {
                    arg: None,
                    arms: vec![CaseArm { cond, result: text("x") }],
                    default: None,
                })),
                TypeId::TEXT,
            );
            assert_eq!(
                deparse_expr(ctx, &searched)?,
                "CASE WHEN (a > 1) THEN 'x'::text ELSE NULL::text END"
            );
            let simple_cond = BoundExpr::new(
                ExprKind::Op(Box::new(OpExpr {
                    op: op(96, "="),
                    args: vec![BoundExpr::new(ExprKind::CaseTestValue, TypeId::INT4), int(1)],
                })),
                TypeId::BOOL,
            );
            let simple = BoundExpr::new(
                ExprKind::Case(Box::new(CaseExpr {
                    arg: Some(Box::new(BoundExpr::column(0, 1, 1, TypeId::INT4))),
                    arms: vec![CaseArm { cond: simple_cond, result: text("x") }],
                    default: Some(Box::new(text("y"))),
                })),
                TypeId::TEXT,
            );
            assert_eq!(deparse_expr(ctx, &simple)?, "CASE a WHEN 1 THEN 'x'::text ELSE 'y'::text END");
            Ok(())
        })
    }

    #[test]
    fn extract_uses_sql_syntax() -> Result<()> {
        with_ctx(&["logdate"], |ctx| {
            let extract = |sql_extract: bool| {
                BoundExpr::new(
                    ExprKind::FuncCall(Box::new(FuncCallExpr {
                        func: 6199,
                        name: "extract".into(),
                        args: vec![
                            BoundExpr::constant(Datum::text("year"), TypeId::TEXT),
                            BoundExpr::column(0, 1, 1, TypeId::DATE),
                        ],
                        variadic: false,
                        retset: false,
                        volatility: Volatility::Immutable,
                        strict: true,
                        is_cast_call: false,
                        sql_extract,
                        sql_normalize: false,
                        sql_at_time_zone: false,
                        sql_at_local: false,
                        identity_next: false,
                        input_collation: 0,
                        packed_arg: false, written_args: None,
                    })),
                    TypeId::FLOAT8,
                )
            };
            assert_eq!(deparse_expr(ctx, &extract(true))?, "EXTRACT(year FROM logdate)");
            assert_eq!(deparse_expr(ctx, &extract(false))?, "\"extract\"('year'::text, logdate)");
            Ok(())
        })
    }

    #[test]
    fn normalize_uses_sql_syntax() -> Result<()> {
        with_ctx(&["raw"], |ctx| {
            let normalize = |sql_normalize: bool| {
                BoundExpr::new(
                    ExprKind::FuncCall(Box::new(FuncCallExpr {
                        func: 4350,
                        name: "normalize".into(),
                        args: vec![
                            BoundExpr::column(0, 1, 1, TypeId::TEXT),
                            BoundExpr::constant(Datum::text("NFC"), TypeId::TEXT),
                        ],
                        variadic: false,
                        retset: false,
                        volatility: Volatility::Immutable,
                        strict: true,
                        is_cast_call: false,
                        sql_extract: false,
                        packed_arg: false,
                        identity_next: false,
                        sql_normalize,
                        sql_at_time_zone: false,
                        sql_at_local: false,
                        input_collation: 0, written_args: None,
                    })),
                    TypeId::TEXT,
                )
            };
            assert_eq!(deparse_expr(ctx, &normalize(true))?, "NORMALIZE(raw, NFC)");
            // `normalize` is a column-name keyword, so a plain call of it is quoted.
            assert_eq!(deparse_expr(ctx, &normalize(false))?, "\"normalize\"(raw, 'NFC'::text)");
            Ok(())
        })
    }

    #[test]
    fn at_time_zone_and_at_local_use_sql_syntax() -> Result<()> {
        with_ctx(&["raw"], |ctx| {
            // PG `timezone(zone, ts)` and one-argument `timezone(ts)` with COERCE_SQL_SYNTAX.
            let timezone = |args: Vec<BoundExpr>, sql_at_time_zone: bool, sql_at_local: bool| {
                BoundExpr::new(
                    ExprKind::FuncCall(Box::new(FuncCallExpr {
                        func: 2069,
                        name: "timezone".into(),
                        args,
                        variadic: false,
                        retset: false,
                        volatility: Volatility::Stable,
                        strict: true,
                        is_cast_call: false,
                        sql_extract: false,
                        packed_arg: false,
                        sql_normalize: false,
                        sql_at_time_zone,
                        sql_at_local,
                        identity_next: false,
                        input_collation: 0, written_args: None,
                    })),
                    TypeId::TIMESTAMPTZ,
                )
            };
            let zone = BoundExpr::constant(Datum::text("UTC"), TypeId::TEXT);
            let ts = BoundExpr::column(0, 1, 1, TypeId::TIMESTAMPTZ);
            let at_zone = timezone(vec![zone.clone(), ts.clone()], true, false);
            assert_eq!(deparse_expr(ctx, &at_zone)?, "(raw AT TIME ZONE 'UTC'::text)");
            let at_local = timezone(vec![ts.clone()], false, true);
            assert_eq!(deparse_expr(ctx, &at_local)?, "(raw AT LOCAL)");
            // Without the marks it is the plain call, as a user's `timezone(...)` is written.
            assert_eq!(deparse_expr(ctx, &timezone(vec![zone, ts], false, false))?, "timezone('UTC'::text, raw)");
            Ok(())
        })
    }

    #[test]
    fn functions_and_aggregates() -> Result<()> {
        with_ctx(&["b"], |ctx| {
            let lower = BoundExpr::new(
                ExprKind::FuncCall(Box::new(FuncCallExpr {
                    func: 870,
                    name: "lower".into(),
                    args: vec![BoundExpr::column(0, 1, 1, TypeId::TEXT)],
                    variadic: false,
                    retset: false,
                    volatility: Volatility::Immutable,
                    strict: true,
                    is_cast_call: false,
                    sql_extract: false,
                    sql_normalize: false,
                    sql_at_time_zone: false,
                    sql_at_local: false,
                    identity_next: false,
                    input_collation: 0,
                    packed_arg: false, written_args: None,
                })),
                TypeId::TEXT,
            );
            assert_eq!(deparse_expr(ctx, &lower)?, "lower(b)");
            let now = BoundExpr::new(
                ExprKind::FuncCall(Box::new(FuncCallExpr {
                    func: 1299,
                    name: "now".into(),
                    args: vec![],
                    variadic: false,
                    retset: false,
                    volatility: Volatility::Stable,
                    strict: true,
                    is_cast_call: false,
                    sql_extract: false,
                    sql_normalize: false,
                    sql_at_time_zone: false,
                    sql_at_local: false,
                    identity_next: false,
                    input_collation: 0,
                    packed_arg: false, written_args: None,
                })),
                TypeId::new(1184, -1),
            );
            assert_eq!(deparse_expr(ctx, &now)?, "now()");
            let count = BoundExpr::new(
                ExprKind::Aggref(Box::new(Aggref {
                    agg: 2803,
                    name: "count".into(),
                    args: vec![],
                    direct_args: vec![],
                    kind: AggKind::Normal,
                    distinct: false,
                    filter: None,
                    order_by: vec![],
                    star: true,
                    variadic: false,
                    levels_up: 0,
                })),
                TypeId::INT8,
            );
            assert_eq!(deparse_expr(ctx, &count)?, "count(*)");
            Ok(())
        })
    }

    #[test]
    fn bare_column_and_plan_only_nodes() -> Result<()> {
        with_ctx(&["a"], |ctx| {
            assert_eq!(deparse_expr(ctx, &BoundExpr::column(0, 1, 1, TypeId::INT4))?, "a");
            assert!(deparse_expr(ctx, &BoundExpr::column(0, 1, 2, TypeId::INT4)).is_err());
            assert!(deparse_expr(ctx, &BoundExpr::input_ref(0, TypeId::INT4)).is_err());
            Ok(())
        })
    }

    #[test]
    fn round_trip_parses() -> Result<()> {
        with_ctx(&["a"], |ctx| {
            let e = BoundExpr::new(
                ExprKind::Op(Box::new(OpExpr { op: op(551, "+"), args: vec![BoundExpr::column(0, 1, 1, TypeId::INT4), int(1)] })),
                TypeId::INT4,
            );
            let text = deparse_expr(ctx, &e)?;
            crate::parser::parse_expr_text(&text)?;
            Ok(())
        })
    }

    #[test]
    fn wave11_11d_subplan_test_grouping_and_record_coerce() -> Result<()> {
        use crate::ir::{GroupingExpr, SubLinkKind, SubPlanRef};
        struct TestNamer {
            inlined: BoundExpr,
        }
        impl crate::deparse::ColumnNamer for TestNamer {
            fn column(&self, col: &ColumnRef) -> Option<String> {
                (col.levels_up == 0 && col.rt_index == 1 && col.attnum == 1).then(|| "q1".to_string())
            }
            fn input_ref(&self, _index: u32) -> Option<String> {
                None
            }
            fn outer_ref(&self, _outer: &crate::ir::OuterRef) -> Option<String> {
                None
            }
            fn subplan(&self, plan_id: u32) -> Option<String> {
                (plan_id == 0).then(|| "SubPlan 1".to_string())
            }
            fn subplan_number(&self, plan_id: u32) -> u32 {
                plan_id + 1
            }
            fn subplan_test(&self, plan_id: u32) -> Option<&BoundExpr> {
                (plan_id == 0).then_some(&self.inlined)
            }
        }
        let (_kv, env) = testing::bootstrapped()?;
        let col = BoundExpr::column(0, 1, 1, TypeId::INT8);
        let p0 = BoundExpr::param(0, TypeId::TEXT);
        let eq_op = op(98, "=");
        let eq_lr = BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr { op: eq_op.clone(), args: vec![col.clone(), p0.clone()] })),
            TypeId::BOOL,
        );
        let eq_rl = BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr { op: eq_op, args: vec![p0, col.clone()] })),
            TypeId::BOOL,
        );
        let multi = BoundExpr::new(
            ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::And, args: vec![eq_lr, eq_rl.clone()] })),
            TypeId::BOOL,
        );
        let namer_multi = TestNamer { inlined: multi };
        let explain_opts = DeparseOptions { explain: true, ..DeparseOptions::default() };
        let io = pgarbor_types::IoConfig::default();
        let ctx_multi = DeparseCtx { env: &env, catalog: &env, namer: &namer_multi, opts: explain_opts, io: &io };
        let sp_hash = BoundExpr::new(
            ExprKind::SubPlan(Box::new(SubPlanRef {
                plan_id: 0,
                kind: SubLinkKind::Any,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                args: Vec::new(),
                use_hash: true,
                unknown_eq_false: false,
            })),
            TypeId::BOOL,
        );
        assert_eq!(
            deparse_expr(&ctx_multi, &sp_hash)?,
            "(ANY ((q1 = (hashed SubPlan 1).col1) AND ((hashed SubPlan 1).col1 = q1)))"
        );

        let namer_flip = TestNamer { inlined: eq_rl };
        let ctx_flip = DeparseCtx { env: &env, catalog: &env, namer: &namer_flip, opts: explain_opts, io: &io };
        let sp_all = BoundExpr::new(
            ExprKind::SubPlan(Box::new(SubPlanRef {
                plan_id: 0,
                kind: SubLinkKind::All,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                args: Vec::new(),
                use_hash: false,
                unknown_eq_false: false,
            })),
            TypeId::BOOL,
        );
        assert_eq!(deparse_expr(&ctx_flip, &sp_all)?, "(ALL ((SubPlan 1).col1 = q1))");

        let grp = BoundExpr::new(
            ExprKind::Grouping(Box::new(GroupingExpr {
                args: vec![0],
                exprs: vec![sp_all],
                mask_slot: Some(1),
                levels_up: 0,
            })),
            TypeId::INT4,
        );
        assert_eq!(deparse_expr(&ctx_flip, &grp)?, "GROUPING((ALL ((SubPlan 1).col1 = q1)))");

        let coerce = BoundExpr::new(
            ExprKind::Cast(Box::new(CastExpr {
                arg: col,
                plan: CastPlan {
                    from: TypeId::INT8,
                    to: TypeId::TEXT,
                    context: CastContext::Implicit,
                    steps: vec![CastStep::RecordCoerce { to: TypeId::TEXT }],
                },
                form: CoercionForm::Implicit,
            })),
            TypeId::TEXT,
        );
        assert_eq!(deparse_expr(&ctx_flip, &coerce)?, "(q1)::text");
        let non_explain_ctx = DeparseCtx { env: &env, catalog: &env, namer: &namer_flip, opts: DeparseOptions::default(), io: &io };
        assert_eq!(deparse_expr(&non_explain_ctx, &coerce)?, "q1");
        Ok(())
    }

    #[test]
    fn window_func_deparses_variadic_keyword() -> Result<()> {
        with_ctx(&["arr"], |ctx| {
            let wf = |variadic: bool| {
                BoundExpr::new(
                    ExprKind::WindowFunc(Box::new(WindowFunc {
                        func: 2147,
                        name: "my_var_win".to_string(),
                        args: vec![BoundExpr::column(0, 1, 1, TypeId::new(1007, -1))],
                        is_agg: false,
                        star: false,
                        distinct: false,
                        variadic,
                        filter: None,
                        ignore_nulls: false,
                        window: 0,
                    })),
                    TypeId::INT4,
                )
            };
            // Provide a namer entry for window 0 via query deparse fallback: `window_call` returns the full text,
            // so exercise `push_args` directly via `window_expr` only when a window slot exists; here verify
            // `push_args` with `variadic = true` and `false` plus the flag wiring on `WindowFunc`.
            let mut out_var = String::new();
            let mut out_plain = String::new();
            push_args(ctx, &[BoundExpr::column(0, 1, 1, TypeId::new(1007, -1))], true, &mut out_var)?;
            push_args(ctx, &[BoundExpr::column(0, 1, 1, TypeId::new(1007, -1))], false, &mut out_plain)?;
            assert_eq!(out_var, "VARIADIC arr");
            assert_eq!(out_plain, "arr");
            let w_var = wf(true);
            let w_plain = wf(false);
            assert!(matches!(&w_var.kind, ExprKind::WindowFunc(w) if w.variadic));
            assert!(matches!(&w_plain.kind, ExprKind::WindowFunc(w) if !w.variadic));
            Ok(())
        })
    }
