use std::cell::Cell;

use pgarbor_types::context::IoConfig;
use pgarbor_types::TypeId;

use super::*;
use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::{Executor, Runtime};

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
    HashJoinOp::new(HashJoinSpec {
        join_type,
        outer: src(outer),
        inner: src(inner),
        outer_keys: vec![BoundExpr::input_ref(0, TypeId::INT4)],
        inner_keys: vec![BoundExpr::input_ref(0, TypeId::INT4)],
        qual,
        outer_width: 2,
        inner_width: 2,
    })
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
    let r = HashJoinOp::new(HashJoinSpec {
        join_type: JoinType::Inner,
        outer: src(Vec::new()),
        inner: src(Vec::new()),
        outer_keys: vec![BoundExpr::input_ref(0, TypeId::INT4)],
        inner_keys: vec![BoundExpr::input_ref(0, TypeId::TEXT)],
        qual: None,
        outer_width: 2,
        inner_width: 2,
    });
    assert!(r.is_err());
}

#[test]
fn key_count_mismatch_is_rejected() {
    let r = HashJoinOp::new(HashJoinSpec {
        join_type: JoinType::Inner,
        outer: src(Vec::new()),
        inner: src(Vec::new()),
        outer_keys: vec![BoundExpr::input_ref(0, TypeId::INT4)],
        inner_keys: Vec::new(),
        qual: None,
        outer_width: 2,
        inner_width: 2,
    });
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
        let mut op = HashJoinOp::new(HashJoinSpec {
            join_type: JoinType::Full,
            outer: src(outer.clone()),
            inner: src(inner.clone()),
            outer_keys: Vec::new(),
            inner_keys: Vec::new(),
            qual: Some(q),
            outer_width: 2,
            inner_width: 2,
        })?;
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
    let mut empty_outer = HashJoinOp::new(HashJoinSpec {
        join_type: JoinType::Full,
        outer: src(Vec::new()),
        inner: src(inner.clone()),
        outer_keys: Vec::new(),
        inner_keys: Vec::new(),
        qual: Some(BoundExpr::bool_const(false)),
        outer_width: 2,
        inner_width: 2,
    })?;
    assert_eq!(
        with_executor(|ex| drain(&mut empty_outer, ex))?,
        vec![cat(nulls(), int_row(Some(3), 20)), cat(nulls(), int_row(Some(4), 21))]
    );
    let mut empty_inner = HashJoinOp::new(HashJoinSpec {
        join_type: JoinType::Full,
        outer: src(outer.clone()),
        inner: src(Vec::new()),
        outer_keys: Vec::new(),
        inner_keys: Vec::new(),
        qual: Some(BoundExpr::bool_const(false)),
        outer_width: 2,
        inner_width: 2,
    })?;
    assert_eq!(
        with_executor(|ex| drain(&mut empty_inner, ex))?,
        vec![cat(int_row(Some(1), 10), nulls()), cat(int_row(Some(2), 11), nulls())]
    );
    // ON TRUE walks the inner bucket in scan order.
    let mut on_true = HashJoinOp::new(HashJoinSpec {
        join_type: JoinType::Full,
        outer: src(outer),
        inner: src(inner),
        outer_keys: Vec::new(),
        inner_keys: Vec::new(),
        qual: None,
        outer_width: 2,
        inner_width: 2,
    })?;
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

#[path = "node_hashjoin_spill_tests.rs"]
mod spill;
