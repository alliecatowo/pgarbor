use super::*;

#[test]
fn percent_bounds_select_nothing_or_everything() -> Result<()> {
    for method in [SampleMethod::Bernoulli, SampleMethod::System] {
        for block in 0..100 {
            assert!(!keeps(method, cutoff(0.0), 7, (block, 1))?);
            assert!(keeps(method, cutoff(100.0), 7, (block, 1))?);
        }
    }
    Ok(())
}

#[test]
fn system_rows_visits_all_blocks_once_and_validates_limit() -> Result<()> {
    assert_eq!(
        SystemRowsSampler::begin(-1, 10, 1).unwrap_err().sqlstate,
        SqlState::INVALID_TABLESAMPLE_ARGUMENT
    );
    let mut s = SystemRowsSampler::begin(5, 7, 42)?;
    let mut seen = Vec::new();
    while let Some(b) = s.next_block() {
        seen.push(b);
    }
    assert_eq!(seen.len(), 7);
    seen.sort();
    assert_eq!(seen, vec![0, 1, 2, 3, 4, 5, 6]);

    let mut capped = SystemRowsSampler::begin(2, 7, 42)?;
    assert!(capped.take_tuple());
    assert!(capped.take_tuple());
    assert!(!capped.take_tuple());
    assert!(capped.next_block().is_none());
    Ok(())
}

#[test]
fn system_time_validates_negative_and_nan() -> Result<()> {
    for bad in [-1.0, f64::NAN] {
        assert_eq!(
            SystemTimeSampler::begin(bad, 5, 1).unwrap_err().sqlstate,
            SqlState::INVALID_TABLESAMPLE_ARGUMENT
        );
    }
    let mut zero = SystemTimeSampler::begin(0.0, 5, 1)?;
    assert!(zero.next_block().is_none());
    Ok(())
}

fn with_exec<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let rng = std::cell::Cell::new(1u128);
    let se = crate::context::SessionEnv::new(
        env,
        pgarbor_types::context::IoConfig::default(),
        &crate::context::NoGuc,
        &crate::context::NoServices,
        &rng,
        0,
        0,
    );
    let mut txn = crate::memtxn::MemTxn::new();
    let mut cx = crate::context::ExecContext::new(&mut txn, se);
    let mut rt = crate::runtime::Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    f(&mut ex)
}

fn sample_spec(method: SampleMethod, param: Datum, repeatable: Option<f64>) -> TableSample {
    use pgarbor_sql::ir::{BoundExpr, ExprKind};
    use pgarbor_types::TypeId;
    let ty = match &param {
        Datum::Float4(_) => TypeId::FLOAT4,
        Datum::Float8(_) => TypeId::FLOAT8,
        Datum::Int8(_) => TypeId::INT8,
        _ => TypeId::INT4,
    };
    TableSample {
        method,
        percent: BoundExpr { kind: ExprKind::Const(param), ty, collation: 0 },
        repeatable: repeatable.map(|seed| BoundExpr {
            kind: ExprKind::Const(Datum::Float8(seed)),
            ty: TypeId::FLOAT8,
            collation: 0,
        }),
    }
}

fn make_rows(count: usize) -> Vec<Row> {
    (0..count).map(|i| vec![Datum::Int4(i as i32)]).collect()
}

#[test]
fn sample_rows_bernoulli_and_system() -> Result<()> {
    with_exec(|ex| {
        let bern_rows = make_rows(100);
        let mut s0 = Sampler::new(&sample_spec(SampleMethod::Bernoulli, Datum::Float4(0.0), Some(7.0)));
        assert!(s0.sample_rows(ex, bern_rows.clone())?.is_empty());

        let mut s100 = Sampler::new(&sample_spec(SampleMethod::Bernoulli, Datum::Float4(100.0), Some(7.0)));
        assert_eq!(s100.sample_rows(ex, bern_rows.clone())?, bern_rows);

        let mut s50 = Sampler::new(&sample_spec(SampleMethod::Bernoulli, Datum::Float4(50.0), Some(42.0)));
        let first = s50.sample_rows(ex, bern_rows.clone())?;
        s50.reset();
        let second = s50.sample_rows(ex, bern_rows.clone())?;
        assert_eq!(first, second);
        assert!(!first.is_empty() && first.len() < bern_rows.len());

        // Span multiple blocks so SYSTEM 50% exercises block-level selection.
        let sys_rows = make_rows((ROWS_PER_BLOCK as usize) * 8);
        let mut sys0 = Sampler::new(&sample_spec(SampleMethod::System, Datum::Float4(0.0), Some(7.0)));
        assert!(sys0.sample_rows(ex, sys_rows.clone())?.is_empty());

        let mut sys100 = Sampler::new(&sample_spec(SampleMethod::System, Datum::Float4(100.0), Some(7.0)));
        assert_eq!(sys100.sample_rows(ex, sys_rows.clone())?, sys_rows);

        let mut sys50 = Sampler::new(&sample_spec(SampleMethod::System, Datum::Float4(50.0), Some(42.0)));
        let sys_first = sys50.sample_rows(ex, sys_rows.clone())?;
        sys50.reset();
        let sys_second = sys50.sample_rows(ex, sys_rows.clone())?;
        assert_eq!(sys_first, sys_second);
        assert!(!sys_first.is_empty() && sys_first.len() < sys_rows.len());
        assert_eq!(sys_first.len() % (ROWS_PER_BLOCK as usize), 0);
        Ok(())
    })
}

#[test]
fn sample_rows_system_rows_and_system_time() -> Result<()> {
    with_exec(|ex| {
        let rows = make_rows((ROWS_PER_BLOCK as usize) * 3 + 5);

        let mut sr0 = Sampler::new(&sample_spec(SampleMethod::SystemRows, Datum::Int8(0), None));
        assert!(sr0.sample_rows(ex, rows.clone())?.is_empty());

        let mut srk = Sampler::new(&sample_spec(SampleMethod::SystemRows, Datum::Int8(7), None));
        let got1 = srk.sample_rows(ex, rows.clone())?;
        assert_eq!(got1.len(), 7);
        srk.reset();
        let got2 = srk.sample_rows(ex, rows.clone())?;
        assert_eq!(got1, got2);

        let mut st0 = Sampler::new(&sample_spec(SampleMethod::SystemTime, Datum::Float8(0.0), None));
        assert!(st0.sample_rows(ex, rows.clone())?.is_empty());

        let mut st_pos = Sampler::new(&sample_spec(SampleMethod::SystemTime, Datum::Float8(10_000.0), None));
        let st_got = st_pos.sample_rows(ex, rows.clone())?;
        assert_eq!(st_got.len(), rows.len());
        Ok(())
    })
}

#[test]
fn sample_rows_system_rows_rescan_updates_limit_and_nblocks() -> Result<()> {
    with_exec(|ex| {
        let small = make_rows((ROWS_PER_BLOCK as usize) + 5);
        let large = make_rows((ROWS_PER_BLOCK as usize) * 4 + 5);

        // Parameterized rescan with different ntuples, keeping traversal repeatable when unchanged.
        let mut sr = Sampler::new(&sample_spec(SampleMethod::SystemRows, Datum::Int8(3), None));
        let got_3a = sr.sample_rows(ex, small.clone())?;
        assert_eq!(got_3a.len(), 3);

        sr.reset();
        sr.spec = sample_spec(SampleMethod::SystemRows, Datum::Int8(7), None);
        let got_7 = sr.sample_rows(ex, small.clone())?;
        assert_eq!(got_7.len(), 7);

        sr.reset();
        sr.spec = sample_spec(SampleMethod::SystemRows, Datum::Int8(3), None);
        let got_3b = sr.sample_rows(ex, small.clone())?;
        assert_eq!(got_3b, got_3a);

        // Growing nblocks across rescans, including 0 -> N rows.
        let mut growing = Sampler::new(&sample_spec(SampleMethod::SystemRows, Datum::Int8(5), None));
        assert!(growing.sample_rows(ex, Vec::new())?.is_empty());

        growing.reset();
        let after_zero = growing.sample_rows(ex, small)?;
        assert_eq!(after_zero.len(), 5);

        growing.reset();
        let grown_1 = growing.sample_rows(ex, large.clone())?;
        assert_eq!(grown_1.len(), 5);

        growing.reset();
        let grown_2 = growing.sample_rows(ex, large)?;
        assert_eq!(grown_2, grown_1);
        Ok(())
    })
}

#[test]
fn sample_rows_system_time_rescan_updates_limit() -> Result<()> {
    with_exec(|ex| {
        let rows = make_rows((ROWS_PER_BLOCK as usize) * 2 + 3);
        let expected = rows.len();
        let mut st = Sampler::new(&sample_spec(SampleMethod::SystemTime, Datum::Float8(10_000.0), None));
        assert_eq!(st.sample_rows(ex, rows.clone())?.len(), expected);
        assert!(matches!(&st.block_sampler, Some(BlockState::Time(s)) if s.millis == 10_000.0));

        st.reset();
        st.spec = sample_spec(SampleMethod::SystemTime, Datum::Float8(0.0), None);
        assert!(st.sample_rows(ex, rows.clone())?.is_empty());

        st.reset();
        st.spec = sample_spec(SampleMethod::SystemTime, Datum::Float8(5_000.0), None);
        assert_eq!(st.sample_rows(ex, rows)?.len(), expected);
        assert!(matches!(&st.block_sampler, Some(BlockState::Time(s)) if s.millis == 5_000.0));
        Ok(())
    })
}

#[test]
fn next_block_row_rescan_updates_limits_and_ticks() -> Result<()> {
    with_exec(|ex| {
        let td = TableDesc {
            oid: 99_999,
            schema: "public".into(),
            name: "ts_test".into(),
            kind: pgarbor_catalog::RelKind::Table,
            cols: Vec::new(),
            indexes: Vec::new(),
            unfinished: Vec::new(),
            checks: Vec::new(),
            virtual_not_null: Vec::new(),
            stored_generated: Vec::new(),
            fks_out: Vec::new(),
            fks_in: Vec::new(),
            renamed_labels: None,
            toast_target: None,
            fill_reserve: 0,
        };
        let mut sr = Sampler::new(&sample_spec(SampleMethod::SystemRows, Datum::Int8(3), None));
        sr.blocks = Some((2, BTreeMap::new()));
        sr.start(ex)?;
        assert!(sr.next_block_row(ex, &td)?.is_none());
        assert!(matches!(&sr.block_sampler, Some(BlockState::Rows(s)) if s.ntuples == 3 && s.probe.nblocks == 2));

        sr.reset();
        sr.spec = sample_spec(SampleMethod::SystemRows, Datum::Int8(7), None);
        sr.blocks = Some((4, BTreeMap::new()));
        sr.start(ex)?;
        assert!(sr.next_block_row(ex, &td)?.is_none());
        assert!(matches!(&sr.block_sampler, Some(BlockState::Rows(s)) if s.ntuples == 7 && s.probe.nblocks == 4));

        sr.reset();
        sr.spec = sample_spec(SampleMethod::SystemRows, Datum::Int8(3), None);
        sr.start(ex)?;
        assert!(sr.next_block_row(ex, &td)?.is_none());
        assert!(matches!(&sr.block_sampler, Some(BlockState::Rows(s)) if s.ntuples == 3 && s.probe.nblocks == 4));

        let mut st = Sampler::new(&sample_spec(SampleMethod::SystemTime, Datum::Float8(10_000.0), None));
        st.blocks = Some((2, BTreeMap::new()));
        st.start(ex)?;
        assert!(st.next_block_row(ex, &td)?.is_none());
        let initial_start = match &st.block_sampler {
            Some(BlockState::Time(s)) => {
                assert_eq!(s.millis, 10_000.0);
                s.start
            }
            _ => return Err(PgError::internal("expected SystemTime block sampler")),
        };
        // Mid-scan call must not reset start timestamp.
        if let Some(BlockState::Time(s)) = st.block_sampler.as_mut() {
            s.probe.doneblocks = 1;
        }
        st.prepare_block_sampler(2, false)?;
        assert!(matches!(&st.block_sampler, Some(BlockState::Time(s)) if s.start == initial_start));

        st.reset();
        st.spec = sample_spec(SampleMethod::SystemTime, Datum::Float8(5_000.0), None);
        st.blocks = Some((3, BTreeMap::new()));
        st.start(ex)?;
        assert!(st.next_block_row(ex, &td)?.is_none());
        assert!(matches!(&st.block_sampler, Some(BlockState::Time(s)) if s.millis == 5_000.0 && s.probe.nblocks == 3));
        Ok(())
    })
}
