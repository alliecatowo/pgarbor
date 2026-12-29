use std::cell::Cell;

use pgarbor_types::context::IoConfig;
use pgarbor_types::TypeId;

use super::*;
use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::Runtime;

/// In-memory row source; `rescan` restarts it.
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
    fn next_into(&mut self, _ex: &mut Executor, out: &mut Row) -> Result<bool> {
        match self.rows.get(self.pos) {
            Some(r) => {
                self.pos += 1;
                out.clear();
                out.extend(r.iter().cloned());
                Ok(true)
            }
            None => Ok(false),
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

/// `(key int4, payload int4)`; a NULL key when `k` is None.
fn int_row(k: Option<i32>, payload: i32) -> Row {
    vec![k.map_or(Datum::Null, Datum::Int4), Datum::Int4(payload)]
}

/// `(key int4, flag bool)`.
fn flag_row(k: Option<i32>, flag: bool) -> Row {
    vec![k.map_or(Datum::Null, Datum::Int4), Datum::Bool(flag)]
}

/// Run `f` with an executor over an empty in-memory transaction.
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

fn drain(op: &mut HashJoinOp, ex: &mut Executor) -> Result<Vec<Row>> {
    let mut out = Vec::new();
    while let Some(r) = op.next(ex)? {
        out.push(r);
    }
    Ok(out)
}

/// Hash join over column 0 of both sides (INT4 keys), two-column rows.
fn join(join_type: JoinType, outer: Vec<Row>, inner: Vec<Row>, qual: Option<BoundExpr>) -> Result<HashJoinOp> {
    HashJoinOp::new(
        join_type,
        src(outer),
        src(inner),
        vec![BoundExpr::input_ref(0, TypeId::INT4)],
        vec![BoundExpr::input_ref(0, TypeId::INT4)],
        qual,
        2,
        2,
    )
}

fn run(join_type: JoinType, outer: Vec<Row>, inner: Vec<Row>, qual: Option<BoundExpr>) -> Result<Vec<Row>> {
    let mut op = join(join_type, outer, inner, qual)?;
    with_executor(|ex| drain(&mut op, ex))
}

fn cat(a: Row, b: Row) -> Row {
    concat(&a, &b)
}

#[test]
fn mismatched_key_types_are_rejected() {
    let r = HashJoinOp::new(
        JoinType::Inner,
        src(Vec::new()),
        src(Vec::new()),
        vec![BoundExpr::input_ref(0, TypeId::INT4)],
        vec![BoundExpr::input_ref(0, TypeId::TEXT)],
        None,
        2,
        2,
    );
    assert!(r.is_err());
}

#[test]
fn key_count_mismatch_is_rejected() {
    let r = HashJoinOp::new(
        JoinType::Inner,
        src(Vec::new()),
        src(Vec::new()),
        vec![BoundExpr::input_ref(0, TypeId::INT4)],
        Vec::new(),
        None,
        2,
        2,
    );
    assert!(r.is_err());
}

#[test]
fn inner_join_emits_cross_product_per_key() -> Result<()> {
    let outer = vec![int_row(Some(1), 10), int_row(Some(1), 11), int_row(Some(2), 12)];
    let inner = vec![int_row(Some(1), 20), int_row(Some(1), 21), int_row(Some(3), 22)];
    let got = run(JoinType::Inner, outer, inner, None)?;
    assert_eq!(
        got,
        // The newest inner row of a key comes first, as in PostgreSQL 18.6 (the chain head).
        vec![
            cat(int_row(Some(1), 10), int_row(Some(1), 21)),
            cat(int_row(Some(1), 10), int_row(Some(1), 20)),
            cat(int_row(Some(1), 11), int_row(Some(1), 21)),
            cat(int_row(Some(1), 11), int_row(Some(1), 20)),
        ]
    );
    Ok(())
}

#[test]
fn left_join_pads_unmatched_outer_rows() -> Result<()> {
    let outer = vec![int_row(Some(1), 10), int_row(Some(3), 11)];
    let inner = vec![int_row(Some(1), 20)];
    let got = run(JoinType::Left, outer, inner, None)?;
    assert_eq!(
        got,
        vec![
            cat(int_row(Some(1), 10), int_row(Some(1), 20)),
            cat(int_row(Some(3), 11), vec![Datum::Null, Datum::Null]),
        ]
    );
    Ok(())
}

#[test]
fn right_join_emits_unmatched_inner_including_null_keys() -> Result<()> {
    let outer = vec![int_row(Some(1), 10)];
    let inner = vec![int_row(Some(1), 20), int_row(Some(2), 21), int_row(None, 22)];
    let got = run(JoinType::Right, outer, inner, None)?;
    let nulls = || vec![Datum::Null, Datum::Null];
    assert_eq!(
        got,
        vec![
            cat(int_row(Some(1), 10), int_row(Some(1), 20)),
            cat(nulls(), int_row(Some(2), 21)),
            cat(nulls(), int_row(None, 22)),
        ]
    );
    Ok(())
}

#[test]
fn full_join_combines_left_padding_and_right_tail() -> Result<()> {
    let outer = vec![int_row(Some(1), 10), int_row(Some(3), 11), int_row(None, 12)];
    let inner = vec![int_row(Some(1), 20), int_row(Some(2), 21), int_row(None, 22)];
    let got = run(JoinType::Full, outer, inner, None)?;
    let nulls = || vec![Datum::Null, Datum::Null];
    assert_eq!(
        got,
        vec![
            cat(int_row(Some(1), 10), int_row(Some(1), 20)),
            cat(int_row(Some(3), 11), nulls()),
            cat(int_row(None, 12), nulls()),
            cat(nulls(), int_row(Some(2), 21)),
            cat(nulls(), int_row(None, 22)),
        ]
    );
    Ok(())
}

#[test]
fn semi_join_emits_each_outer_row_once() -> Result<()> {
    let outer = vec![int_row(Some(1), 10), int_row(Some(1), 11), int_row(Some(2), 12)];
    let inner = vec![int_row(Some(1), 20), int_row(Some(1), 21)];
    let got = run(JoinType::Semi, outer, inner, None)?;
    assert_eq!(got, vec![int_row(Some(1), 10), int_row(Some(1), 11)]);
    Ok(())
}

#[test]
fn anti_join_emits_rows_without_match() -> Result<()> {
    let outer = vec![int_row(Some(1), 10), int_row(Some(2), 11), int_row(None, 12)];
    let inner = vec![int_row(Some(1), 20)];
    let got = run(JoinType::Anti, outer, inner, None)?;
    assert_eq!(got, vec![int_row(Some(2), 11), int_row(None, 12)]);
    Ok(())
}

#[test]
fn null_keys_never_match() -> Result<()> {
    let outer = vec![int_row(None, 10)];
    let inner = vec![int_row(None, 20)];
    assert_eq!(run(JoinType::Inner, outer.clone(), inner.clone(), None)?, Vec::<Row>::new());
    assert_eq!(run(JoinType::Anti, outer, inner, None)?, vec![int_row(None, 10)]);
    Ok(())
}

#[test]
fn residual_qual_failing_for_all_candidates_leaves_left_row_unmatched() -> Result<()> {
    // Combined row is [outer key, outer flag, inner key, inner flag]; qual = inner flag.
    let qual = Some(BoundExpr::input_ref(3, TypeId::BOOL));
    let outer = vec![flag_row(Some(1), true)];
    let inner = vec![flag_row(Some(1), false), flag_row(Some(1), false)];
    let got = run(JoinType::Left, outer, inner, qual)?;
    assert_eq!(got, vec![cat(flag_row(Some(1), true), vec![Datum::Null, Datum::Null])]);
    Ok(())
}

#[test]
fn rescan_replays_full_join_output() -> Result<()> {
    let outer = vec![int_row(Some(1), 10), int_row(Some(3), 11)];
    let inner = vec![int_row(Some(1), 20), int_row(Some(2), 21)];
    let mut op = join(JoinType::Full, outer, inner, None)?;
    with_executor(|ex| {
        let first = drain(&mut op, ex)?;
        op.rescan(ex, &[])?;
        let second = drain(&mut op, ex)?;
        assert_eq!(first, second);
        Ok(())
    })
}

#[test]
fn keyless_full_join_matches_pg_merge_full_join_order() -> Result<()> {
    let nulls = || vec![Datum::Null, Datum::Null];
    let outer = vec![int_row(Some(1), 10), int_row(Some(2), 11)];
    let inner = vec![int_row(Some(3), 20), int_row(Some(4), 21)];
    for q in [BoundExpr::bool_const(false), BoundExpr::null(TypeId::BOOL)] {
        let mut op = HashJoinOp::new(
            JoinType::Full,
            src(outer.clone()),
            src(inner.clone()),
            Vec::new(),
            Vec::new(),
            Some(q),
            2,
            2,
        )?;
        let want = vec![
            cat(nulls(), int_row(Some(3), 20)),
            cat(nulls(), int_row(Some(4), 21)),
            cat(int_row(Some(1), 10), nulls()),
            cat(int_row(Some(2), 11), nulls()),
        ];
        with_executor(|ex| {
            assert_eq!(drain(&mut op, ex)?, want);
            assert_eq!(op.removed, 0);
            // Rescan with unchanged epoch reuses the built table and replays inner-first order.
            op.rescan(ex, &[])?;
            assert_eq!(drain(&mut op, ex)?, want);
            Ok(())
        })?;
    }
    // Empty outer and empty inner edge cases with ON FALSE.
    let mut empty_outer = HashJoinOp::new(
        JoinType::Full,
        src(Vec::new()),
        src(inner.clone()),
        Vec::new(),
        Vec::new(),
        Some(BoundExpr::bool_const(false)),
        2,
        2,
    )?;
    assert_eq!(
        with_executor(|ex| drain(&mut empty_outer, ex))?,
        vec![cat(nulls(), int_row(Some(3), 20)), cat(nulls(), int_row(Some(4), 21))]
    );
    let mut empty_inner = HashJoinOp::new(
        JoinType::Full,
        src(outer.clone()),
        src(Vec::new()),
        Vec::new(),
        Vec::new(),
        Some(BoundExpr::bool_const(false)),
        2,
        2,
    )?;
    assert_eq!(
        with_executor(|ex| drain(&mut empty_inner, ex))?,
        vec![cat(int_row(Some(1), 10), nulls()), cat(int_row(Some(2), 11), nulls())]
    );
    // ON TRUE walks the inner bucket in scan order.
    let mut on_true = HashJoinOp::new(
        JoinType::Full,
        src(outer),
        src(inner),
        Vec::new(),
        Vec::new(),
        None,
        2,
        2,
    )?;
    assert_eq!(
        with_executor(|ex| drain(&mut on_true, ex))?,
        vec![
            cat(int_row(Some(1), 10), int_row(Some(3), 20)),
            cat(int_row(Some(1), 10), int_row(Some(4), 21)),
            cat(int_row(Some(2), 11), int_row(Some(3), 20)),
            cat(int_row(Some(2), 11), int_row(Some(4), 21)),
        ]
    );
    Ok(())
}

#[test]
fn right_semi_emits_each_matching_inner_row_once() -> Result<()> {
    let outer = vec![int_row(Some(1), 10), int_row(Some(1), 11), int_row(Some(2), 12), int_row(None, 13)];
    let inner = vec![int_row(Some(1), 20), int_row(Some(1), 20), int_row(Some(1), 21), int_row(Some(3), 22), int_row(None, 23)];
    let got = run(JoinType::RightSemi, outer, inner, None)?;
    // Newest inner row in the bucket is probed first; duplicates are distinct inner rows.
    assert_eq!(got, vec![int_row(Some(1), 21), int_row(Some(1), 20), int_row(Some(1), 20)]);
    Ok(())
}

#[test]
fn right_semi_residual_qual_waits_for_matching_outer() -> Result<()> {
    let qual = Some(BoundExpr::input_ref(1, TypeId::BOOL));
    let outer = vec![flag_row(Some(1), false), flag_row(Some(1), true), flag_row(Some(1), true)];
    let inner = vec![flag_row(Some(1), true)];
    let mut op = join(JoinType::RightSemi, outer, inner, qual)?;
    let got = with_executor(|ex| drain(&mut op, ex))?;
    assert_eq!(got, vec![flag_row(Some(1), true)]);
    // Third outer row skips the already-matched inner row without re-evaluating qual.
    assert_eq!(op.removed, 1);
    Ok(())
}

#[test]
fn right_anti_emits_unmatched_inner_including_null_keys() -> Result<()> {
    let outer = vec![int_row(Some(1), 10), int_row(None, 11)];
    let inner = vec![int_row(Some(1), 20), int_row(Some(1), 21), int_row(Some(2), 22), int_row(None, 23)];
    assert_eq!(run(JoinType::RightAnti, outer, inner, None)?, vec![int_row(Some(2), 22), int_row(None, 23)]);
    assert_eq!(
        run(JoinType::RightAnti, Vec::new(), vec![int_row(Some(1), 20), int_row(None, 21)], None)?,
        vec![int_row(Some(1), 20), int_row(None, 21)]
    );
    assert_eq!(run(JoinType::RightAnti, vec![int_row(Some(1), 10)], Vec::new(), None)?, Vec::<Row>::new());
    Ok(())
}

#[test]
fn right_semi_and_right_anti_rescan() -> Result<()> {
    for jt in [JoinType::RightSemi, JoinType::RightAnti] {
        let outer = vec![int_row(Some(1), 10), int_row(Some(1), 11)];
        let inner = vec![int_row(Some(1), 20), int_row(Some(2), 21), int_row(None, 22)];
        let mut op = join(jt, outer, inner, None)?;
        with_executor(|ex| {
            let first = drain(&mut op, ex)?;
            op.rescan(ex, &[])?;
            let second = drain(&mut op, ex)?;
            assert_eq!(first, second);
            Ok(())
        })?;
    }
    Ok(())
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn parallel_shared_hash_join_matches_serial() -> Result<()> {
    let sort_key = |r: &Row| format!("{r:?}");
    let inner_all = vec![int_row(Some(1), 20), int_row(Some(1), 21), int_row(Some(2), 22), int_row(Some(4), 23), int_row(None, 24)];
    let outer_0 = vec![int_row(Some(1), 10), int_row(Some(2), 11), int_row(None, 12)];
    let outer_1 = vec![int_row(Some(1), 13), int_row(Some(3), 14), int_row(None, 15)];
    let mut outer_all = outer_0.clone();
    outer_all.extend(outer_1.clone());

    for jt in [JoinType::Inner, JoinType::Right, JoinType::Full, JoinType::RightSemi, JoinType::RightAnti] {
        let mut expected = run(jt, outer_all.clone(), inner_all.clone(), None)?;
        expected.sort_by_key(sort_key);

        let shared = Arc::new(SharedHashTable::new(2));
        let (mut rows_0, mut rows_1) = (Vec::new(), Vec::new());
        std::thread::scope(|scope| {
            let s0 = Arc::clone(&shared);
            let s1 = Arc::clone(&shared);
            let o0 = outer_0.clone();
            let o1 = outer_1.clone();
            let i0 = inner_all.clone();
            // Worker 0 supplies all inner rows; worker 1 supplies none, proving worker 1 waits
            // at the build barrier and never probes a partial/empty table.
            let t0 = scope.spawn(move || -> Result<Vec<Row>> {
                let mut op = join(jt, o0, i0, None)?;
                op.shared = Some(SharedHandle { table: s0, build_done: false, probe_done: false });
                with_executor(|ex| drain(&mut op, ex))
            });
            let t1 = scope.spawn(move || -> Result<Vec<Row>> {
                let mut op = join(jt, o1, Vec::new(), None)?;
                op.shared = Some(SharedHandle { table: s1, build_done: false, probe_done: false });
                with_executor(|ex| drain(&mut op, ex))
            });
            rows_0 = t0.join().expect("thread 0")?;
            rows_1 = t1.join().expect("thread 1")?;
            Ok::<(), PgError>(())
        })?;
        let mut got = rows_0;
        got.extend(rows_1);
        got.sort_by_key(sort_key);
        assert_eq!(got, expected, "mismatch for join type {jt:?}");
    }
    Ok(())
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn parallel_shared_hash_join_abort_wakes_waiter() -> Result<()> {
    let shared = Arc::new(SharedHashTable::new(2));
    let waiter = Arc::clone(&shared);
    std::thread::scope(|scope| {
        let t = scope.spawn(move || {
            with_executor(|ex| waiter.build_and_sync(ex, Vec::new(), false, |_, _| Ok(None)).map(|_| ()))
        });
        std::thread::yield_now();
        shared.abort();
        assert!(t.join().expect("waiter").is_err());
    });
    Ok(())
}

#[test]
fn full_join_tail_follows_pg_bucket_order() -> Result<()> {
    let nulls = || vec![Datum::Null, Datum::Null];
    let outer = vec![int_row(Some(3), 20), int_row(Some(4), 40)];
    let inner = vec![int_row(Some(1), 10), int_row(Some(2), 20), int_row(Some(3), 30)];

    // 1024 buckets (analyzed small table, merge:1000,1013): hash(2)&1023=246 < hash(1)&1023=838.
    let mut op_1024 = join(JoinType::Full, outer.clone(), inner.clone(), None)?;
    op_1024.tail_nbuckets = Some(1024);
    assert_eq!(
        with_executor(|ex| drain(&mut op_1024, ex))?,
        vec![
            cat(int_row(Some(3), 20), int_row(Some(3), 30)),
            cat(int_row(Some(4), 40), nulls()),
            cat(nulls(), int_row(Some(2), 20)),
            cat(nulls(), int_row(Some(1), 10)),
        ]
    );

    // 4096 buckets (unanalyzed default estimate): hash(1)&4095=1862 < hash(2)&4095=3318.
    let mut op_4096 = join(JoinType::Full, outer, inner, None)?;
    op_4096.tail_nbuckets = Some(4096);
    assert_eq!(
        with_executor(|ex| drain(&mut op_4096, ex))?,
        vec![
            cat(int_row(Some(3), 20), int_row(Some(3), 30)),
            cat(int_row(Some(4), 40), nulls()),
            cat(nulls(), int_row(Some(1), 10)),
            cat(nulls(), int_row(Some(2), 20)),
        ]
    );

    // NULL keys land in bucket 0 ahead of non-NULL unmatched buckets.
    let mut with_null = join(
        JoinType::Full,
        vec![int_row(Some(1), 10), int_row(Some(3), 11), int_row(None, 12)],
        vec![int_row(Some(1), 20), int_row(Some(2), 21), int_row(None, 22)],
        None,
    )?;
    with_null.tail_nbuckets = Some(1024);
    assert_eq!(
        with_executor(|ex| drain(&mut with_null, ex))?,
        vec![
            cat(int_row(Some(1), 10), int_row(Some(1), 20)),
            cat(int_row(Some(3), 11), nulls()),
            cat(int_row(None, 12), nulls()),
            cat(nulls(), int_row(None, 22)),
            cat(nulls(), int_row(Some(2), 21)),
        ]
    );
    Ok(())
}

#[test]
fn resolve_hash_key_type_handles_user_alias_base_type() -> Result<()> {
    use pgarbor_catalog::ddl::ext_spec::{DefItem, DefVal, QName};
    use pgarbor_types::names::TypeName;

    let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let qn = |name: &str| QName { schema: Some("public".to_string()), name: name.to_string() };
    let def = |name: &str, value: Option<DefVal>| DefItem { name: name.to_string(), value, pos: None, arg_pos: None };
    let tn = |name: &str| TypeName {
        schema: None,
        name: name.to_string(),
        quoted: false,
        typmods: Vec::new(),
        deferred_typmod: None,
        array_dims: 0,
        interval_range: None,
    };
    let mut alias_oid = 0;
    let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
        let shell = t.create_shell_type(&qn("int8alias1"))?;
        let mk_io = |name: &str, arg: u32, ret: u32, body: &str| pgarbor_catalog::model::Function {
            oid: 0,
            name: name.to_string(),
            namespace: 2200,
            owner: 10,
            kind: pgarbor_catalog::model::FuncKind::Function,
            language: 12,
            args: vec![pgarbor_catalog::model::FuncArg { name: String::new(), type_oid: arg, mode: pgarbor_catalog::model::ArgMode::In, default: None }],
            ret,
            retset: false,
            volatility: pgarbor_catalog::model::FuncVolatility::Immutable,
            strict: true,
            security_definer: false,
            leakproof: false,
            parallel: b's',
            cost: 1.0,
            rows: 0.0,
            support: 0,
            body: body.to_string(),
            probin: None,
            sql_body: None,
            extensions: Vec::new(),
            config: Vec::new(),
            acl: None,
            depends_on: Vec::new(),
        };
        t.create_function(&mk_io("int8alias1in", 2275, shell, "int8in"), false)?;
        t.create_function(&mk_io("int8alias1out", shell, 2275, "int8out"), false)?;
        alias_oid = t.create_base_type(
            &qn("int8alias1"),
            &[
                def("input", Some(DefVal::Oper(qn("int8alias1in")))),
                def("output", Some(DefVal::Oper(qn("int8alias1out")))),
                def("like", Some(DefVal::Type { tn: tn("int8"), setof: false, qname: None })),
            ],
        )?;
        Ok(())
    })?;
    assert_eq!(resolve_hash_key_type(&env, TypeId::INT8, TypeId::of(alias_oid)), Some(TypeId::INT8));
    assert_eq!(resolve_hash_key_type(&env, TypeId::INT4, TypeId::TEXT), None);
    Ok(())
}

/// Sort rows into a canonical multiset order for spill vs unspilled parity checks.
fn sorted_rows(mut rows: Vec<Row>) -> Vec<String> {
    let mut out: Vec<String> = rows.drain(..).map(|r| format!("{r:?}")).collect();
    out.sort_unstable();
    out
}

struct WorkMemGuc {
    work_mem: &'static str,
    multiplier: &'static str,
}

impl crate::context::GucAccess for WorkMemGuc {
    fn get(&self, name: &str) -> Option<String> {
        match name {
            "work_mem" => Some(self.work_mem.to_string()),
            "hash_mem_multiplier" => Some(self.multiplier.to_string()),
            _ => None,
        }
    }
    fn set(&self, _name: &str, _value: &str, _is_local: bool) -> Result<String> {
        Err(PgError::internal("WorkMemGuc is read-only"))
    }
    fn check_setting(&self, _name: &str, _value: &str) -> Result<()> {
        Err(PgError::internal("WorkMemGuc is read-only"))
    }
    fn check_reset(&self, _name: &str) -> Result<()> {
        Err(PgError::internal("WorkMemGuc is read-only"))
    }
    fn check_parameter_name(&self, _name: &str) -> Result<()> {
        Err(PgError::internal("WorkMemGuc is read-only"))
    }
    fn settings(&self) -> Result<Vec<pgarbor_catalog::session::SettingRow>> {
        Ok(Vec::new())
    }
}

fn with_work_mem<T>(work_mem: &'static str, multiplier: &'static str, f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let mut txn = MemTxn::new();
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let guc = WorkMemGuc { work_mem, multiplier };
    let services = NoServices;
    let rng = Cell::new(1u128);
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    f(&mut ex)
}

fn spill_dataset() -> (Vec<Row>, Vec<Row>) {
    let mut inner = Vec::with_capacity(3200);
    let mut outer = Vec::with_capacity(1600);
    // Distinct matching and unmatched inner keys, including text payloads so rows exceed 64kB.
    for i in 0..2500i32 {
        inner.push(vec![Datum::Int4(i), Datum::Text(format!("inner-{i:05}-payload"))]);
    }
    // Duplicate keys on both sides.
    for d in 0..50i32 {
        for k in 0..5i32 {
            inner.push(vec![Datum::Int4(k * 7), Datum::Text(format!("dup-in-{k}-{d}"))]);
        }
    }
    // NULL keys on inner side.
    for n in 0..20i32 {
        inner.push(vec![Datum::Null, Datum::Text(format!("null-in-{n}"))]);
    }
    // Outer rows: overlapping, disjoint, duplicate, and NULL keys.
    for i in (0..3000i32).step_by(2) {
        outer.push(vec![Datum::Int4(i), Datum::Text(format!("outer-{i:05}-payload"))]);
    }
    for d in 0..10i32 {
        outer.push(vec![Datum::Int4(7), Datum::Text(format!("dup-out-{d}"))]);
    }
    for n in 0..15i32 {
        outer.push(vec![Datum::Null, Datum::Text(format!("null-out-{n}"))]);
    }
    (outer, inner)
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn multi_batch_spill_matches_unspilled_for_all_join_types() -> Result<()> {
    let (outer, inner) = spill_dataset();
    let all_types = [
        JoinType::Inner,
        JoinType::Left,
        JoinType::Right,
        JoinType::Full,
        JoinType::Semi,
        JoinType::Anti,
        JoinType::RightSemi,
        JoinType::RightAnti,
    ];
    for jt in all_types {
        let mut unspilled_op = join(jt, outer.clone(), inner.clone(), None)?;
        unspilled_op.hash_mem_limit = Some(64 << 20);
        let expected = with_executor(|ex| drain(&mut unspilled_op, ex))?;
        assert!(
            unspilled_op.spill.as_ref().is_some_and(|s| s.nbatch == 1),
            "unspilled run unexpectedly spilled for {jt:?}"
        );

        let mut spilled_op = join(jt, outer.clone(), inner.clone(), None)?;
        // Exercise work_mem = '64kB' with multiplier 1.0 (hash_mem = 64 KiB) via ExecContext GUC.
        let got = with_work_mem("64kB", "1.0", |ex| drain(&mut spilled_op, ex))?;
        let report = spilled_op.scan_counters().hash_table.expect("spilled hash_table report");
        assert!(report.batches > 1, "expected batches > 1 for {jt:?}, got {}", report.batches);
        assert_eq!(report.first_batches, 1, "expected original_batches == 1 for {jt:?}");
        assert!(report.kilobytes > 0, "expected peak_memory_kb > 0 for {jt:?}");
        assert_eq!(
            sorted_rows(got),
            sorted_rows(expected),
            "row parity mismatch for spilled {jt:?} (batches={})",
            report.batches
        );
        assert_eq!(
            spilled_op.spill.as_ref().map(|s| s.disk.current_bytes()),
            Some(0),
            "temp spill files were not cleaned up for {jt:?}"
        );
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn multi_batch_spill_handles_skew_and_all_null_keys() -> Result<()> {
    // Heavy skew interleaved with distinct keys: must spill cleanly with batches > 1 and
    // preserve every duplicate and NULL-key row.
    let mut inner = Vec::with_capacity(2500);
    for i in 0..2000i32 {
        inner.push(vec![Datum::Int4(42), Datum::Text(format!("skew-{i:04}-xxxxxxxxxxxxxxxx"))]);
        if i % 4 == 0 {
            let k = 1000 + i;
            inner.push(vec![Datum::Int4(k), Datum::Text(format!("dist-{k:04}-yyyyyyyyyyyyyyyy"))]);
        }
    }
    let outer = vec![
        vec![Datum::Int4(42), Datum::Text("probe-skew".into())],
        vec![Datum::Int4(1040), Datum::Text("probe-dist".into())],
        vec![Datum::Int4(9999), Datum::Text("probe-miss".into())],
        vec![Datum::Null, Datum::Text("probe-null".into())],
    ];
    for jt in [JoinType::Inner, JoinType::Left, JoinType::Right, JoinType::Full, JoinType::RightAnti] {
        let mut unspilled = join(jt, outer.clone(), inner.clone(), None)?;
        unspilled.hash_mem_limit = Some(64 << 20);
        let want = with_executor(|ex| drain(&mut unspilled, ex))?;

        let mut spilled = join(jt, outer.clone(), inner.clone(), None)?;
        let got = with_work_mem("64kB", "1.0", |ex| drain(&mut spilled, ex))?;
        let report = spilled.scan_counters().hash_table.expect("spill report");
        assert!(report.batches > 1, "expected skew run to spill for {jt:?}");
        assert_eq!(sorted_rows(got), sorted_rows(want), "skew mismatch for {jt:?}");
        assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));
    }

    // All-leading skew followed by distinct keys: PG disables growth when a split makes no
    // progress, terminating cleanly with exact parity.
    let mut leading_skew = Vec::with_capacity(2200);
    for i in 0..2000i32 {
        leading_skew.push(vec![Datum::Int4(42), Datum::Text(format!("lead-{i:04}-xxxxxxxx"))]);
    }
    for i in 1000..1200i32 {
        leading_skew.push(vec![Datum::Int4(i), Datum::Text(format!("tail-{i:04}-yyyyyyyy"))]);
    }
    let mut unspilled = join(JoinType::Full, outer.clone(), leading_skew.clone(), None)?;
    unspilled.hash_mem_limit = Some(64 << 20);
    let want = with_executor(|ex| drain(&mut unspilled, ex))?;
    let mut guarded = join(JoinType::Full, outer, leading_skew, None)?;
    let got = with_work_mem("64kB", "1.0", |ex| drain(&mut guarded, ex))?;
    assert_eq!(sorted_rows(got), sorted_rows(want));
    assert_eq!(guarded.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));

    // All NULL inner keys: cannot be partitioned across batches, must terminate cleanly
    // and never lose unmatched NULL-key rows.
    let null_inner: Vec<Row> = (0..1500i32)
        .map(|i| vec![Datum::Null, Datum::Text(format!("null-inner-{i:04}-payload"))])
        .collect();
    let null_outer = vec![
        vec![Datum::Null, Datum::Text("null-outer".into())],
        vec![Datum::Int4(1), Datum::Text("non-null-outer".into())],
    ];
    for jt in [JoinType::Inner, JoinType::Left, JoinType::Right, JoinType::Full, JoinType::Anti, JoinType::RightAnti] {
        let mut unspilled = join(jt, null_outer.clone(), null_inner.clone(), None)?;
        unspilled.hash_mem_limit = Some(64 << 20);
        let want = with_executor(|ex| drain(&mut unspilled, ex))?;

        let mut spilled = join(jt, null_outer.clone(), null_inner.clone(), None)?;
        let got = with_work_mem("64kB", "1.0", |ex| drain(&mut spilled, ex))?;
        assert_eq!(sorted_rows(got), sorted_rows(want), "all-null mismatch for {jt:?}");
        assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn multi_batch_spill_rescan_replays_exact_rows_and_tracks_builds() -> Result<()> {
    let (outer, inner) = spill_dataset();
    for jt in [JoinType::Inner, JoinType::Left, JoinType::Full, JoinType::RightAnti] {
        let mut unspilled = join(jt, outer.clone(), inner.clone(), None)?;
        unspilled.hash_mem_limit = Some(64 << 20);
        let want = with_executor(|ex| drain(&mut unspilled, ex))?;

        let mut spilled = join(jt, outer.clone(), inner.clone(), None)?;
        with_work_mem("64kB", "1.0", |ex| {
            let first = drain(&mut spilled, ex)?;
            let r1 = spilled.scan_counters().hash_table.expect("report 1");
            assert!(r1.batches > 1, "first run did not spill for {jt:?}");
            assert_eq!(r1.builds, 1);
            assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));

            spilled.rescan(ex, &[])?;
            let second = drain(&mut spilled, ex)?;
            let r2 = spilled.scan_counters().hash_table.expect("report 2");
            assert!(r2.batches > 1, "second run did not spill for {jt:?}");
            assert_eq!(r2.builds, 2, "rescan should accumulate builds for {jt:?}");
            assert_eq!(sorted_rows(first), sorted_rows(want.clone()), "first mismatch for {jt:?}");
            assert_eq!(sorted_rows(second), sorted_rows(want), "second mismatch for {jt:?}");
            assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));
            Ok(())
        })?;
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn multi_batch_spill_with_residual_qual_and_work_mem_multiplier() -> Result<()> {
    let inner: Vec<Row> = (0..3000i32)
        .map(|i| vec![Datum::Int4(i), Datum::Bool(i % 2 == 0)])
        .collect();
    let outer: Vec<Row> = (0..3000i32)
        .map(|i| vec![Datum::Int4(i), Datum::Bool(i % 3 == 0)])
        .collect();
    // Combined row is [outer key, outer flag, inner key, inner flag]; qual = inner flag.
    let qual = Some(BoundExpr::input_ref(3, TypeId::BOOL));
    for jt in [JoinType::Inner, JoinType::Left, JoinType::Right, JoinType::Full, JoinType::Semi, JoinType::Anti] {
        let mut unspilled = join(jt, outer.clone(), inner.clone(), qual.clone())?;
        unspilled.hash_mem_limit = Some(64 << 20);
        let want = with_executor(|ex| drain(&mut unspilled, ex))?;

        let mut spilled = join(jt, outer.clone(), inner.clone(), qual.clone())?;
        let got = with_work_mem("64kB", "2.0", |ex| drain(&mut spilled, ex))?;
        let report = spilled.scan_counters().hash_table.expect("report");
        assert!(report.batches > 1, "expected batches > 1 with 64kB * 2.0 for {jt:?}");
        assert_eq!(sorted_rows(got), sorted_rows(want), "qual mismatch for {jt:?}");
        assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn multi_batch_spill_empty_batch_zero_and_dynamic_resplit() -> Result<()> {
    // Construct inner keys that all hash to batch != 0 when nbatch = 4, leaving batch 0 empty.
    let nbuckets = 1024usize;
    let mut inner = Vec::new();
    let mut outer = Vec::new();
    let mut k = 0i32;
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    while inner.len() < 120 {
        let encoded = encode_key_vec(&env, &[KeyColumn::asc(TypeId::INT4)], &[Datum::Int4(k)])?;
        let h = hash_bytes_u32(&encoded);
        if batch_of(h, nbuckets, 4) != 0 {
            inner.push(vec![Datum::Int4(k), Datum::Text(format!("inner-{k}"))]);
            if inner.len() % 2 == 0 {
                outer.push(vec![Datum::Int4(k), Datum::Text(format!("outer-{k}"))]);
            }
        }
        k += 1;
    }
    // Verify batch_of doubling invariant: moving from 2->4 only keeps b or moves to b+2.
    for h in [0u32, 1, 7, 42, 0xdead_beef, u32::MAX] {
        let b2 = batch_of(h, nbuckets, 2);
        let b4 = batch_of(h, nbuckets, 4);
        assert!(b4 == b2 || b4 == b2 + 2, "hash {h}: b2={b2}, b4={b4}");
    }
    // NULL key hash (0) always lands in batch 0 regardless of nbatch.
    for nb in [1, 2, 4, 8, 16, 64] {
        assert_eq!(batch_of(0, nbuckets, nb), 0);
    }

    // Run a large Inner join that forces multiple doublings (including secondary splits during
    // advance_batch) and verify exact parity vs unspilled.
    let mut big_inner: Vec<Row> = inner;
    let mut big_outer: Vec<Row> = outer;
    for i in 10_000..14_000i32 {
        big_inner.push(vec![Datum::Int4(i), Datum::Text(format!("big-i-{i:05}-padding-text"))]);
        if i % 3 == 0 {
            big_outer.push(vec![Datum::Int4(i), Datum::Text(format!("big-o-{i:05}-padding-text"))]);
        }
    }
    let mut unspilled = join(JoinType::Inner, big_outer.clone(), big_inner.clone(), None)?;
    unspilled.hash_mem_limit = Some(64 << 20);
    let want = with_executor(|ex| drain(&mut unspilled, ex))?;

    let mut spilled = join(JoinType::Inner, big_outer, big_inner, None)?;
    let got = with_work_mem("64kB", "1.0", |ex| drain(&mut spilled, ex))?;
    let report = spilled.scan_counters().hash_table.expect("report");
    assert!(report.batches >= 4, "expected >= 4 batches, got {}", report.batches);
    assert_eq!(sorted_rows(got), sorted_rows(want));
    assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));
    Ok(())
}

#[test]
fn direct_projection_matches_full_join_and_spill_semantics() -> Result<()> {
    let outer = vec![int_row(Some(1), 10), int_row(Some(1), 11), int_row(Some(3), 12), int_row(None, 13)];
    let inner = vec![int_row(Some(1), 20), int_row(Some(1), 21), int_row(Some(2), 22), int_row(None, 23)];

    // Project (inner.payload [slot 3], outer.payload [slot 1]).
    let proj_both = ProjSlot::compile(
        &[BoundExpr::input_ref(3, TypeId::INT4), BoundExpr::input_ref(1, TypeId::INT4)],
        2,
        2,
    )
    .expect("proj_both");
    assert_eq!(proj_both, vec![ProjSlot::FromInner(1), ProjSlot::FromOuter(1)]);
    // Out-of-range or non-InputRef falls back to None.
    assert!(ProjSlot::compile(&[BoundExpr::input_ref(4, TypeId::INT4)], 2, 2).is_none());
    assert!(ProjSlot::compile(&[BoundExpr::bool_const(true)], 2, 2).is_none());

    for jt in [JoinType::Inner, JoinType::Left, JoinType::Right, JoinType::Full] {
        let mut full_op = join(jt, outer.clone(), inner.clone(), None)?;
        let want: Vec<Row> = with_executor(|ex| drain(&mut full_op, ex))?
            .into_iter()
            .map(|r| vec![r[3].clone(), r[1].clone()])
            .collect();
        let mut proj_op = join(jt, outer.clone(), inner.clone(), None)?;
        proj_op.proj = Some(proj_both.clone());
        let got = with_executor(|ex| drain(&mut proj_op, ex))?;
        assert_eq!(got, want, "direct projection mismatch for {jt:?}");
    }

    // Semi and Anti project from outer slots only.
    let proj_outer = ProjSlot::compile(&[BoundExpr::input_ref(1, TypeId::INT4)], 2, 2).expect("proj_outer");
    for jt in [JoinType::Semi, JoinType::Anti] {
        let mut full_op = join(jt, outer.clone(), inner.clone(), None)?;
        let want: Vec<Row> = with_executor(|ex| drain(&mut full_op, ex))?
            .into_iter()
            .map(|r| vec![r[1].clone()])
            .collect();
        let mut proj_op = join(jt, outer.clone(), inner.clone(), None)?;
        proj_op.proj = Some(proj_outer.clone());
        let got = with_executor(|ex| drain(&mut proj_op, ex))?;
        assert_eq!(got, want, "direct projection mismatch for {jt:?}");
    }

    // Multi-batch disk spill with direct projection.
    #[cfg(not(target_arch = "wasm32"))]
    {
        let (so, si) = spill_dataset();
        let mut unproj = join(JoinType::Inner, so.clone(), si.clone(), None)?;
        unproj.hash_mem_limit = Some(64 << 20);
        let want: Vec<Row> = with_executor(|ex| drain(&mut unproj, ex))?
            .into_iter()
            .map(|r| vec![r[3].clone(), r[1].clone()])
            .collect();

        let mut spilled = join(JoinType::Inner, so, si, None)?;
        spilled.proj = Some(proj_both);
        let got = with_work_mem("64kB", "1.0", |ex| drain(&mut spilled, ex))?;
        assert!(spilled.scan_counters().hash_table.expect("report").batches > 1);
        assert_eq!(sorted_rows(got), sorted_rows(want));
        assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));
    }
    Ok(())
}

fn drain_into(op: &mut HashJoinOp, ex: &mut Executor) -> Result<Vec<Row>> {
    let mut out = Vec::new();
    let mut buf = Vec::new();
    while op.next_into(ex, &mut buf)? {
        out.push(buf.clone());
    }
    Ok(out)
}

#[test]
fn next_into_matches_next_across_all_join_types_and_reuses_buffers() -> Result<()> {
    let all_types = [
        JoinType::Inner,
        JoinType::Left,
        JoinType::Right,
        JoinType::Full,
        JoinType::Semi,
        JoinType::Anti,
        JoinType::RightSemi,
        JoinType::RightAnti,
    ];
    let outer = vec![
        flag_row(Some(1), true),
        flag_row(Some(1), false),
        flag_row(Some(2), true),
        flag_row(Some(3), false),
        flag_row(None, true),
    ];
    let inner = vec![
        flag_row(Some(1), true),
        flag_row(Some(1), false),
        flag_row(Some(2), false),
        flag_row(Some(4), true),
        flag_row(None, false),
    ];
    let quals = [None, Some(BoundExpr::input_ref(3, TypeId::BOOL))];
    for jt in all_types {
        for qual in &quals {
            let mut via_next = join(jt, outer.clone(), inner.clone(), qual.clone())?;
            let want = with_executor(|ex| drain(&mut via_next, ex))?;
            let mut via_into = join(jt, outer.clone(), inner.clone(), qual.clone())?;
            with_executor(|ex| {
                let first = drain_into(&mut via_into, ex)?;
                assert_eq!(first, want, "next_into mismatch for {jt:?} qual={qual:?}");
                via_into.rescan(ex, &[])?;
                let second = drain_into(&mut via_into, ex)?;
                assert_eq!(second, want, "rescan next_into mismatch for {jt:?} qual={qual:?}");
                Ok(())
            })?;
        }
    }
    // Verify zero reallocation on the hot LocalInt Inner no-qual path after warmup row.
    let hot_outer: Vec<Row> = (0..100i32).map(|i| int_row(Some(i), i)).collect();
    let hot_inner: Vec<Row> = (0..100i32).map(|i| int_row(Some(i), i * 10)).collect();
    let mut hot = join(JoinType::Inner, hot_outer, hot_inner, None)?;
    with_executor(|ex| {
        let mut buf = Vec::with_capacity(4);
        let mut count = 0usize;
        let mut prev_ptr = std::ptr::null();
        let mut prev_probe_ptr = std::ptr::null();
        while hot.next_into(ex, &mut buf)? {
            count += 1;
            if count >= 2 {
                // Two pre-sized buffers alternate via swap with zero reallocations.
                let cur = buf.as_ptr();
                if count == 2 {
                    prev_ptr = cur;
                } else if count == 3 {
                    prev_probe_ptr = cur;
                } else {
                    assert!(cur == prev_ptr || cur == prev_probe_ptr, "unexpected realloc on row {count}");
                }
            }
        }
        assert_eq!(count, 100);
        Ok(())
    })?;
    Ok(())
}
