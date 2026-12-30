use super::*;

fn int(v: i32) -> Datum {
    Datum::Int4(v)
}

#[test]
fn row_spool_returns_rows_in_order_from_memory_and_from_disk() {
    for memory in [1 << 20, 16] {
        let mut spool = RowSpool::new(memory);
        let rows: Vec<Vec<Datum>> = (0..5).map(|i| vec![int(i), Datum::Null]).collect();
        for row in &rows {
            spool.push(row).unwrap();
        }
        assert_eq!(spool.file.get_ref().is_rolled(), memory == 16);
        spool.rewind().unwrap();
        assert_eq!(spool.next_batch(3).unwrap(), rows[..3]);
        assert_eq!(spool.next_batch(3).unwrap(), rows[3..]);
        assert!(spool.next_batch(3).unwrap().is_empty());
    }
}

#[test]
fn row_spool_stays_in_memory_without_a_filesystem() {
    let mut spool = RowSpool::new(spool_memory(false));
    let row = vec![Datum::Text("x".repeat(1 << 20).into())];
    let count = spool_memory(true) / (1 << 20) + 1;
    for _ in 0..count {
        spool.push(&row).unwrap();
    }
    assert!(!spool.file.get_ref().is_rolled());
    spool.rewind().unwrap();
    assert_eq!(spool.next_batch(count + 1).unwrap().len(), count);
}

#[test]
fn expand_row_without_dropped_slots_is_identity() {
    let out = expand_row(&[false, false], "t", vec![int(1), int(2)]).unwrap();
    assert_eq!(out, vec![int(1), int(2)]);
}

#[test]
fn expand_row_fills_dropped_slots_with_null() {
    let out = expand_row(&[false, true, false], "t", vec![int(1), int(2)]).unwrap();
    assert_eq!(out.len(), 3);
    assert_eq!(out[0], int(1));
    assert!(out[1].is_null());
    assert_eq!(out[2], int(2));
}

#[test]
fn expand_row_width_mismatch_is_internal_error() {
    let err = expand_row(&[false, false], "t", vec![int(1)]).unwrap_err();
    assert_eq!(err.sqlstate.code(), "XX000");
}

/// Bind, plan (when the statement has one) and execute one SQL statement on `cx`.
fn run_sql(cx: &mut ExecContext, sql: &str) -> Result<ExecResult> {
    let raw = pgarbor_sql::parse_one(sql)?;
    let bound = {
        let bctx = BindContext {
            env: &cx.se.env,
            session: BindSession { database: "postgres".to_string() },
            io_config: cx.se.io.clone(),
            statement_timestamp: cx.se.txn_ts,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        pgarbor_sql::bind(&raw, &bctx)?
    };
    let plan = {
        let pctx = PlanContext {
            env: &cx.se.env,
            param_types: bound.param_types.clone(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: FunctionInlining::new(|| Ok(crate::spi::bind_context(cx, &cx.se.env, &[], false).into())),
        };
        // Utility statements have no plan; `execute` takes `None` for them.
        pgarbor_plan::plan(&bound.statement, &pctx).ok()
    };
    crate::execute::execute(&bound.statement, plan.as_ref(), cx)
}

/// Run `f` over a fresh bootstrapped catalog in an in-memory transaction.
fn with_session<T>(f: impl FnOnce(&mut ExecContext) -> Result<T>) -> Result<T> {
    let guc = crate::context::NoGuc;
    let services = crate::context::NoServices;
    let rng = std::cell::Cell::new(12345u128);
    let (kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let mut txn = crate::memtxn::MemTxn::new();
    txn.kv = kv;
    let se = crate::context::SessionEnv::new(env, pgarbor_types::IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);
    f(&mut cx)
}

#[test]
fn ctas_creates_table_and_reports_row_count() -> Result<()> {
    with_session(|cx| {
        let tag = run_sql(cx, "CREATE TABLE t_ctas AS SELECT 1 AS a UNION ALL SELECT 2")?.tag().to_string();
        assert_eq!(tag, "SELECT 2");
        assert_eq!(run_sql(cx, "SELECT a FROM t_ctas")?.row_count(), 2);
        Ok(())
    })
}

#[test]
fn ctas_with_no_data_creates_empty_table() -> Result<()> {
    with_session(|cx| {
        let tag = run_sql(cx, "CREATE TABLE t_nodata AS SELECT 1 AS a WITH NO DATA")?.tag().to_string();
        assert_eq!(tag, "CREATE TABLE AS");
        assert_eq!(run_sql(cx, "SELECT a FROM t_nodata")?.row_count(), 0);
        Ok(())
    })
}

#[test]
fn ctas_if_not_exists_skip_does_not_run_query() -> Result<()> {
    with_session(|cx| {
        run_sql(cx, "CREATE TABLE t_skip AS SELECT 1 AS a")?;
        let tag = run_sql(cx, "CREATE TABLE IF NOT EXISTS t_skip AS SELECT 1 AS a UNION ALL SELECT 2")?
            .tag()
            .to_string();
        assert_eq!(tag, "CREATE TABLE AS");
        assert_eq!(run_sql(cx, "SELECT a FROM t_skip")?.row_count(), 1);
        Ok(())
    })
}

#[test]
fn refresh_matview_replaces_rows() -> Result<()> {
    with_session(|cx| {
        run_sql(cx, "CREATE TABLE t_base AS SELECT 1 AS a")?;
        run_sql(cx, "CREATE MATERIALIZED VIEW mv_t AS SELECT a FROM t_base")?;
        run_sql(cx, "INSERT INTO t_base VALUES (2)")?;
        assert_eq!(run_sql(cx, "SELECT a FROM mv_t")?.row_count(), 1);
        let tag = run_sql(cx, "REFRESH MATERIALIZED VIEW mv_t")?.tag().to_string();
        assert_eq!(tag, "REFRESH MATERIALIZED VIEW");
        assert_eq!(run_sql(cx, "SELECT a FROM mv_t")?.row_count(), 2);
        Ok(())
    })
}

#[test]
fn concurrent_refresh_checks_all_rows_for_duplicates_before_indexing() -> Result<()> {
    with_session(|cx| {
        run_sql(cx, "CREATE TABLE t_base (id int, v int)")?;
        run_sql(cx, "CREATE MATERIALIZED VIEW mv_t AS SELECT id, v FROM t_base")?;
        run_sql(cx, "CREATE UNIQUE INDEX ON mv_t (id)")?;
        run_sql(cx, "INSERT INTO t_base VALUES (1, 1), (1, 2), (1, 1)")?;
        let err = run_sql(cx, "REFRESH MATERIALIZED VIEW CONCURRENTLY mv_t").err().expect("duplicate rows");
        assert_eq!(err.sqlstate, SqlState::CARDINALITY_VIOLATION);
        Ok(())
    })
}

#[test]
fn matview_stays_unmasked_while_ctas_stays_masked() -> Result<()> {
    use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
    use std::rc::Rc;

    with_session(|cx| {
        run_sql(cx, "CREATE TABLE pii (id int, email text)")?;
        run_sql(cx, "INSERT INTO pii VALUES (1, 'alice@example.com')")?;
        let mut reg = MaskRegistry::new();
        reg.register(
            MaskPolicy::new("public", "pii", "email", MaskRule::Redact)
                .with_exempt_role("auditor"),
        );
        cx.stmt.masking = Some(Rc::new(crate::context::MaskConfig {
            registry: reg.clone(),
            role: "analyst".into(),
            branch: "main".into(),
            salt: b"salt".to_vec(),
        }));

        // C-P0-1: Masked role is refused (42501) on CREATE MATERIALIZED VIEW over a masked relation.
        let err = run_sql(cx, "CREATE MATERIALIZED VIEW mv_pii AS SELECT id, email FROM pii")
            .err()
            .expect("masked role must be denied CREATE MATERIALIZED VIEW");
        assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);

        // Exempt role succeeds and stores unmasked rows.
        cx.stmt.masking = Some(Rc::new(crate::context::MaskConfig {
            registry: reg.clone(),
            role: "auditor".into(),
            branch: "main".into(),
            salt: b"salt".to_vec(),
        }));
        run_sql(cx, "CREATE MATERIALIZED VIEW mv_pii AS SELECT id, email FROM pii")?;
        run_sql(cx, "INSERT INTO pii VALUES (2, 'bob@example.com')")?;
        run_sql(cx, "REFRESH MATERIALIZED VIEW mv_pii")?;

        // C-P0-1: Masked role is refused (42501) on REFRESH MATERIALIZED VIEW over a masked relation.
        cx.stmt.masking = Some(Rc::new(crate::context::MaskConfig {
            registry: reg,
            role: "analyst".into(),
            branch: "main".into(),
            salt: b"salt".to_vec(),
        }));
        let err = run_sql(cx, "REFRESH MATERIALIZED VIEW mv_pii")
            .err()
            .expect("masked role must be denied REFRESH MATERIALIZED VIEW");
        assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);

        // CTAS remains masked for the issuing session.
        run_sql(cx, "CREATE TABLE ctas_pii AS SELECT id, email FROM pii")?;

        // Clear masking to inspect the underlying stored rows of both relations.
        cx.stmt.masking = None;
        let ExecResult::Rows { rows: mv_rows, .. } = run_sql(cx, "SELECT id, email FROM mv_pii ORDER BY id")? else {
            panic!("expected rows");
        };
        assert_eq!(
            mv_rows,
            vec![
                vec![Datum::Int4(1), Datum::Text("alice@example.com".into())],
                vec![Datum::Int4(2), Datum::Text("bob@example.com".into())],
            ]
        );
        let ExecResult::Rows { rows: ctas_rows, .. } = run_sql(cx, "SELECT id, email FROM ctas_pii ORDER BY id")? else {
            panic!("expected rows");
        };
        assert_eq!(
            ctas_rows,
            vec![
                vec![Datum::Int4(1), Datum::Text("[REDACTED]".into())],
                vec![Datum::Int4(2), Datum::Text("[REDACTED]".into())],
            ]
        );
        Ok(())
    })
}

#[test]
fn ctas_with_table_to_xml_stays_masked() -> Result<()> {
    use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
    use std::rc::Rc;

    with_session(|cx| {
        run_sql(cx, "CREATE TABLE pii_xml (id int, email text)")?;
        run_sql(cx, "INSERT INTO pii_xml VALUES (1, 'alice@example.com')")?;
        let mut reg = MaskRegistry::new();
        reg.register(MaskPolicy::new("public", "pii_xml", "email", MaskRule::Redact));
        cx.stmt.masking = Some(Rc::new(crate::context::MaskConfig {
            registry: reg,
            role: "analyst".into(),
            branch: "main".into(),
            salt: b"salt".to_vec(),
        }));

        run_sql(
            cx,
            "CREATE TABLE ctas_xml AS SELECT table_to_xml('pii_xml'::regclass, false, false, '')::text AS doc",
        )?;

        cx.stmt.masking = None;
        let ExecResult::Rows { rows, .. } = run_sql(cx, "SELECT doc FROM ctas_xml")? else {
            panic!("expected rows");
        };
        let Datum::Text(xml) = &rows[0][0] else {
            panic!("expected text xml, got {:?}", rows[0][0]);
        };
        assert!(xml.contains("[REDACTED]"), "expected redacted xml, got: {xml}");
        assert!(!xml.contains("alice@example.com"), "xml leaked plaintext PII: {xml}");
        Ok(())
    })
}

#[test]
fn matview_with_table_to_xml_stays_masked() -> Result<()> {
    use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
    use std::rc::Rc;

    with_session(|cx| {
        run_sql(cx, "CREATE TABLE pii_mv_xml (id int, email text)")?;
        run_sql(cx, "INSERT INTO pii_mv_xml VALUES (1, 'alice@example.com')")?;
        let mut reg = MaskRegistry::new();
        reg.register(MaskPolicy::new("public", "pii_mv_xml", "email", MaskRule::Redact));
        let analyst = Rc::new(crate::context::MaskConfig {
            registry: reg,
            role: "analyst".into(),
            branch: "main".into(),
            salt: b"salt".to_vec(),
        });
        cx.stmt.masking = Some(Rc::clone(&analyst));

        // Static regclass arg puts the masked table in depends_on, failing closed (42501).
        let err = run_sql(
            cx,
            "CREATE MATERIALIZED VIEW mv_xml_static AS SELECT table_to_xml('pii_mv_xml'::regclass, false, false, '')::text AS doc",
        )
        .err()
        .expect("static regclass table_to_xml over masked table must be denied");
        assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);

        // Runtime table_to_xml/query_to_xml bypass depends_on and must stay masked (C-P0-1b).
        // Schema-qualify because REFRESH MATERIALIZED VIEW runs under restricted search_path.
        run_sql(
            cx,
            "CREATE MATERIALIZED VIEW mv_xml AS SELECT query_to_xml('SELECT email FROM public.pii_mv_xml ORDER BY id', false, false, '')::text AS doc",
        )?;
        run_sql(
            cx,
            "CREATE MATERIALIZED VIEW mv_xml_dyn AS SELECT table_to_xml(('public.pii_mv_xml'::text)::regclass, false, false, '')::text AS doc",
        )?;

        cx.stmt.masking = None;
        for mv in ["mv_xml", "mv_xml_dyn"] {
            let ExecResult::Rows { rows, .. } = run_sql(cx, &format!("SELECT doc FROM {mv}"))? else {
                panic!("expected rows");
            };
            let Datum::Text(xml) = &rows[0][0] else {
                panic!("expected text xml, got {:?}", rows[0][0]);
            };
            assert!(xml.contains("[REDACTED]"), "CREATE MV {mv} xml not redacted: {xml}");
            assert!(!xml.contains("alice@example.com"), "CREATE MV {mv} leaked plaintext PII: {xml}");
        }

        run_sql(cx, "INSERT INTO pii_mv_xml VALUES (2, 'bob@example.com')")?;
        cx.stmt.masking = Some(analyst);
        run_sql(cx, "REFRESH MATERIALIZED VIEW mv_xml")?;
        run_sql(cx, "REFRESH MATERIALIZED VIEW mv_xml_dyn")?;

        cx.stmt.masking = None;
        for mv in ["mv_xml", "mv_xml_dyn"] {
            let ExecResult::Rows { rows, .. } = run_sql(cx, &format!("SELECT doc FROM {mv}"))? else {
                panic!("expected rows");
            };
            let Datum::Text(xml) = &rows[0][0] else {
                panic!("expected text xml, got {:?}", rows[0][0]);
            };
            assert!(xml.contains("[REDACTED]"), "REFRESH MV {mv} xml not redacted: {xml}");
            assert!(!xml.contains("alice@example.com"), "REFRESH MV {mv} leaked alice: {xml}");
            assert!(!xml.contains("bob@example.com"), "REFRESH MV {mv} leaked bob: {xml}");
        }
        Ok(())
    })
}

#[test]
fn matview_with_no_data_over_masked_view_denied() -> Result<()> {
    use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
    use std::rc::Rc;

    with_session(|cx| {
        run_sql(cx, "CREATE TABLE pii_base (id int, email text)")?;
        run_sql(cx, "CREATE VIEW v_pii AS SELECT id, email FROM pii_base")?;
        run_sql(cx, "CREATE VIEW v_pii_2 AS SELECT id, email FROM v_pii")?;
        let mut reg = MaskRegistry::new();
        reg.register(MaskPolicy::new("public", "pii_base", "email", MaskRule::Redact));
        cx.stmt.masking = Some(Rc::new(crate::context::MaskConfig {
            registry: reg,
            role: "analyst".into(),
            branch: "main".into(),
            salt: b"salt".to_vec(),
        }));

        let err1 = run_sql(cx, "CREATE MATERIALIZED VIEW mv_v AS SELECT * FROM v_pii WITH NO DATA")
            .err()
            .expect("WITH NO DATA over masked view must be denied");
        assert_eq!(err1.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);

        let err2 = run_sql(cx, "CREATE MATERIALIZED VIEW mv_v2 AS SELECT * FROM v_pii_2 WITH NO DATA")
            .err()
            .expect("WITH NO DATA over nested masked view must be denied");
        assert_eq!(err2.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
        Ok(())
    })
}

#[test]
fn default_table_to_xml_stays_masked() -> Result<()> {
    use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
    use std::rc::Rc;

    with_session(|cx| {
        run_sql(cx, "CREATE TABLE pii_def (id int, email text)")?;
        run_sql(cx, "INSERT INTO pii_def VALUES (1, 'alice@example.com')")?;
        run_sql(
            cx,
            "CREATE TABLE sink_def (id int, doc text DEFAULT table_to_xml('pii_def'::regclass, false, false, '')::text)",
        )?;
        let mut reg = MaskRegistry::new();
        reg.register(MaskPolicy::new("public", "pii_def", "email", MaskRule::Redact));
        cx.stmt.masking = Some(Rc::new(crate::context::MaskConfig {
            registry: reg,
            role: "analyst".into(),
            branch: "main".into(),
            salt: b"salt".to_vec(),
        }));

        run_sql(cx, "INSERT INTO sink_def (id) VALUES (1)")?;

        cx.stmt.masking = None;
        let ExecResult::Rows { rows, .. } = run_sql(cx, "SELECT doc FROM sink_def")? else {
            panic!("expected rows");
        };
        let Datum::Text(xml) = &rows[0][0] else {
            panic!("expected text xml, got {:?}", rows[0][0]);
        };
        assert!(xml.contains("[REDACTED]"), "DEFAULT xml not redacted: {xml}");
        assert!(!xml.contains("alice@example.com"), "DEFAULT xml leaked plaintext PII: {xml}");
        Ok(())
    })
}
