//! Wave 3G tests: anonymous record hashing (PG 18.7 `rowtypes.c:1036`), `VACUUM FULL pg_class`
//! non-blocking lock mode, and `VACUUM (FREEZE)` after concurrent `GRANT` on `pg_database`.
use crate::support::{execute, rows, session};
use pgarbor_types::Datum;

#[test]
fn hash_agg_anonymous_records_match_pg187_shape_checks() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "SET enable_sort = off");
    execute(&mut s, "SET enable_hashagg = on");

    // Shared columns agree with different column counts -> 42804.
    for sql in [
        "SELECT DISTINCT r FROM (VALUES (row(1, 2)), (row(1))) v(r)",
        "SELECT DISTINCT r FROM (VALUES (row(1)), (row(1, 2))) v(r)",
        "SELECT r, count(*) FROM (VALUES (row(1, 2)), (row(1))) v(r) GROUP BY r",
        "SELECT DISTINCT r FROM (VALUES (row(null::int, 2)), (row(null::int))) v(r)",
        "SELECT DISTINCT r FROM (VALUES (row()), (row(1))) v(r)",
        "SELECT count(DISTINCT r) FROM (VALUES (row(1, 2)), (row(1))) v(r)",
    ] {
        let err = s.simple_query(sql).expect_err(sql);
        assert_eq!(err.sqlstate.code(), "42804", "{sql}: {err:?}");
        assert_eq!(
            err.message,
            "cannot compare record types with different numbers of columns",
            "{sql}"
        );
    }

    // Shared columns agree with dissimilar types -> 42804.
    let err = s
        .simple_query("SELECT DISTINCT r FROM (VALUES (row(1, 2)), (row(1, 'a'::text))) v(r)")
        .expect_err("dissimilar types");
    assert_eq!(err.sqlstate.code(), "42804");
    assert_eq!(
        err.message,
        "cannot compare dissimilar column types integer and text at record column 2"
    );

    // Shared columns disagree -> no error, distinct groups returned.
    for sql in [
        "SELECT DISTINCT r FROM (VALUES (row(1, 2)), (row(2))) v(r)",
        "SELECT DISTINCT r FROM (VALUES (row(null::int, 2)), (row(1))) v(r)",
        "SELECT DISTINCT r FROM (VALUES (row(1, 2)), (row(2, 'a'::text))) v(r)",
    ] {
        let got = rows(&mut s, sql);
        assert_eq!(got.len(), 2, "{sql}: {got:?}");
    }

    // Equal empty records collapse to a single group.
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM (SELECT DISTINCT r FROM (VALUES (row()), (row())) v(r)) q"),
        vec![vec![Datum::Int8(1)]]
    );
}

#[test]
fn vacuum_full_pg_class_does_not_take_access_exclusive() {
    let (db, mut s1) = crate::support::open_main();
    let mut s2 = session(&db, "main");
    execute(&mut s1, "BEGIN");
    execute(&mut s1, "SELECT count(*) FROM pg_class");
    execute(&mut s2, "VACUUM FULL pg_class");
    execute(&mut s1, "COMMIT");
    assert!(!rows(&mut s2, "SELECT oid FROM pg_class WHERE oid = 1259").is_empty());
}

#[test]
fn vacuum_freeze_after_concurrent_database_grant_keeps_datfrozenxid_monotonic() {
    let (db, mut s1) = crate::support::open_main();
    let mut s2 = session(&db, "main");
    let mut s3 = session(&db, "main");
    execute(&mut s1, "CREATE ROLE w3_temp_grantee");
    execute(&mut s3, "CREATE TEMP TABLE frozen_witness (x xid)");
    execute(
        &mut s3,
        "INSERT INTO frozen_witness SELECT datfrozenxid FROM pg_database WHERE datname = current_catalog",
    );
    execute(&mut s1, "BEGIN");
    execute(&mut s1, "GRANT TEMP ON DATABASE postgres TO w3_temp_grantee");
    execute(&mut s1, "COMMIT");
    execute(&mut s2, "VACUUM (FREEZE)");
    let retreated = rows(
        &mut s3,
        "SELECT 'datfrozenxid retreated' FROM pg_database \
         WHERE datname = current_catalog \
           AND age(datfrozenxid) > (SELECT min(age(x)) FROM frozen_witness)",
    );
    assert!(retreated.is_empty(), "expected no retreat, got {retreated:?}");
}

#[test]
fn age_stays_constant_in_readonly_txn_while_other_thread_allocates_xids() {
    let (db, mut s_ro) = crate::support::open_main();
    execute(&mut s_ro, "CREATE TABLE age_witness (x xid)");
    execute(&mut s_ro, "INSERT INTO age_witness SELECT datfrozenxid FROM pg_database WHERE datname = current_catalog");
    execute(&mut s_ro, "BEGIN READ ONLY");
    let before = rows(&mut s_ro, "SELECT age(x) FROM age_witness");

    let db_writer = db.clone();
    let writer = std::thread::spawn(move || {
        let mut sw = session(&db_writer, "main");
        for _ in 0..25 {
            execute(&mut sw, "SELECT txid_current()");
        }
    });
    writer.join().expect("writer thread");

    let after = rows(&mut s_ro, "SELECT age(x) FROM age_witness");
    execute(&mut s_ro, "COMMIT");
    assert_eq!(before, after, "age(x) drifted inside read-only transaction");
}

#[test]
fn dynamic_masking_covers_extended_cursor_rowsink_copy_types_and_spi_isolation() {
    use pgarbor::row_stream::{RowBatch, RowSink};
    use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
    use pgarbor_exec::context::MaskConfig;
    use std::cell::RefCell;
    use std::rc::Rc;

    struct CaptureSink {
        rows: Vec<Vec<Option<String>>>,
    }
    impl RowSink for CaptureSink {
        fn send(&mut self, batch: RowBatch<'_>) -> pgarbor_common::Result<()> {
            for r in batch.rows {
                let decoded = r.into_iter().map(|f| f.map(|b| String::from_utf8(b).unwrap())).collect();
                self.rows.push(decoded);
            }
            Ok(())
        }
    }

    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE DOMAIN mask_dom_txt AS text");
    execute(&mut s, "CREATE DOMAIN mask_dom_int AS int");
    execute(
        &mut s,
        "CREATE TABLE m_users (id int, email mask_dom_txt, secret text, d_int mask_dom_int, ch \"char\")",
    );
    execute(
        &mut s,
        "INSERT INTO m_users SELECT g, 'u' || g || '@example.com', 'sec-' || g, g, 'a'::\"char\" FROM generate_series(1, 300) g",
    );
    // PL/pgSQL trigger copies real `NEW.secret` into audit table; must see unmasked data.
    execute(&mut s, "CREATE TABLE m_audit (real_secret text)");
    execute(
        &mut s,
        "CREATE FUNCTION m_audit_fn() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN INSERT INTO m_audit SELECT secret FROM m_users WHERE id = NEW.id; RETURN NEW; END $$",
    );
    execute(&mut s, "CREATE TRIGGER m_audit_trg AFTER INSERT ON m_users FOR EACH ROW EXECUTE FUNCTION m_audit_fn()");
    execute(
        &mut s,
        "CREATE FUNCTION m_read_secret(p_id int) RETURNS text LANGUAGE sql AS $$ SELECT secret FROM m_users WHERE id = p_id $$",
    );

    let mut reg = MaskRegistry::new();
    reg.register(MaskPolicy::new("public", "m_users", "id", MaskRule::Nullify));
    reg.register(MaskPolicy::new("public", "m_users", "email", MaskRule::SaltedEmail));
    reg.register(MaskPolicy::new("public", "m_users", "secret", MaskRule::Redact));
    s.set_masking(Some(MaskConfig {
        registry: reg.clone(),
        role: "analyst".into(),
        branch: "main".into(),
        salt: b"wave46-salt".to_vec(),
    }));

    // 1. Extended protocol Parse/Bind/Execute.
    s.parse("p1", "SELECT id, email, secret FROM m_users WHERE id = $1", &[]).unwrap();
    s.bind("c1", "p1", &[], &[Some(b"1".to_vec())], &[]).unwrap();
    let ext_rows = s.execute("c1", 0).unwrap().rows;
    assert_eq!(ext_rows.len(), 1);
    assert!(ext_rows[0][0].is_none(), "INT4 Nullify must yield NULL");
    let ext_email = std::str::from_utf8(ext_rows[0][1].as_deref().unwrap()).unwrap();
    assert!(ext_email.starts_with("user_") && ext_email.ends_with("@example.invalid"), "{ext_email}");
    assert_eq!(ext_rows[0][2].as_deref(), Some(b"[REDACTED]".as_slice()));

    // 2. DECLARE CURSOR / FETCH.
    execute(&mut s, "BEGIN");
    execute(&mut s, "DECLARE mc CURSOR FOR SELECT id, secret FROM m_users WHERE id <= 2 ORDER BY id");
    let fetched = rows(&mut s, "FETCH ALL FROM mc");
    assert_eq!(fetched, vec![vec![Datum::Null, Datum::Text("[REDACTED]".into())]; 2]);
    execute(&mut s, "COMMIT");

    // 3. >256-row RowSink streaming path (masks before outlet.put).
    let sink = Rc::new(RefCell::new(CaptureSink { rows: Vec::new() }));
    s.set_row_sink(Some(sink.clone()));
    let _ = s.simple_query("SELECT id, secret FROM m_users ORDER BY id").unwrap();
    s.set_row_sink(None);
    assert_eq!(sink.borrow().rows.len(), 300);
    assert!(sink.borrow().rows.iter().all(|r| r[0].is_none() && r[1].as_deref() == Some("[REDACTED]")));

    // 4. COPY <table> TO STDOUT and COPY (SELECT ...) TO STDOUT.
    let copied_tbl = Rc::new(RefCell::new(Vec::<u8>::new()));
    struct SharedChan(Rc<RefCell<Vec<u8>>>);
    impl pgarbor::CopyChannel for SharedChan {
        fn start(&mut self, _: pgarbor_sql::ir::CopyDirection, _: bool, _: usize) -> pgarbor_common::Result<()> { Ok(()) }
        fn read_chunk(&mut self) -> pgarbor_common::Result<Option<Vec<u8>>> { Ok(None) }
        fn write_chunk(&mut self, data: &[u8]) -> pgarbor_common::Result<()> {
            self.0.borrow_mut().extend_from_slice(data);
            Ok(())
        }
    }
    s.set_copy_channel(Some(Box::new(SharedChan(copied_tbl.clone()))));
    execute(&mut s, "COPY (SELECT id, secret FROM m_users WHERE id = 1) TO STDOUT");
    let copy_query_out = String::from_utf8(copied_tbl.borrow().clone()).unwrap();
    assert_eq!(copy_query_out, "\\N\t[REDACTED]\n");
    copied_tbl.borrow_mut().clear();
    execute(&mut s, "COPY m_users (id, secret) TO STDOUT");
    let copy_tbl_out = String::from_utf8(copied_tbl.borrow().clone()).unwrap();
    assert_eq!(copy_tbl_out.lines().count(), 300);
    assert!(copy_tbl_out.lines().all(|l| l == "\\N\t[REDACTED]"));
    s.set_copy_channel(None);

    // 5. SPI isolation: trigger & SQL function see real unmasked secret.
    execute(&mut s, "INSERT INTO m_users VALUES (999, 'n@example.com', 'real-999', 9, 'z'::\"char\")");
    let audited = rows(&mut s, "SELECT real_secret FROM m_audit");
    assert_eq!(audited, vec![vec![Datum::Text("real-999".into())]]);
    let fn_val = rows(&mut s, "SELECT m_read_secret(999)");
    assert_eq!(fn_val, vec![vec![Datum::Text("real-999".into())]]);

    // 6. 0-row empty salt returns 22023.
    s.set_masking(Some(MaskConfig { registry: reg, role: "analyst".into(), branch: "main".into(), salt: Vec::new() }));
    let err = s.simple_query("SELECT email FROM m_users WHERE false").unwrap_err();
    assert_eq!(err.sqlstate.code(), "22023");

    // 7. Non-text domain-over-int4 and "char" return 42804.
    for (col, sql) in [("d_int", "SELECT d_int FROM m_users WHERE false"), ("ch", "SELECT ch FROM m_users WHERE false")] {
        let mut r = MaskRegistry::new();
        r.register(MaskPolicy::new("public", "m_users", col, MaskRule::Redact));
        s.set_masking(Some(MaskConfig { registry: r, role: "analyst".into(), branch: "main".into(), salt: b"s".to_vec() }));
        let err = s.simple_query(sql).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42804", "{col}: {err:?}");
    }
}
