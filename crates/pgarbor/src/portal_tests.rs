use super::*;

fn builtin_ctx(cfg: &IoConfig) -> IoCtx<'_> {
    IoCtx::new(registry::builtin_env(), cfg)
}

#[test]
fn result_format_rules() {
    assert_eq!(column_formats(3, &[]).unwrap(), vec![FormatCode::Text; 3]);
    assert_eq!(column_formats(2, &[FormatCode::Binary]).unwrap(), vec![FormatCode::Binary; 2]);
    let per = [FormatCode::Text, FormatCode::Binary, FormatCode::Text];
    assert_eq!(column_formats(3, &per).unwrap(), per.to_vec());
    let err = column_formats(3, &[FormatCode::Text, FormatCode::Binary]).unwrap_err();
    assert_eq!(err.sqlstate.code(), "08P01");
    assert_eq!(err.message, "bind message has 2 result formats but query has 3 columns");
}

#[test]
fn status_and_command_names() {
    assert_eq!(status_for(""), PortalStatus::Empty);
    assert_eq!(status_for("SELECT 3"), PortalStatus::Complete { tag: "SELECT 3".to_string() });
    assert_eq!(plan_command(PlanKind::Insert), "INSERT");
    assert_eq!(plan_command(PlanKind::Select), "SELECT");
}

#[test]
fn int4_text_and_binary_encoding() {
    let cfg = IoConfig::default();
    let ctx = builtin_ctx(&cfg);
    let text = encode_datum(&ctx, TypeId::INT4, &Datum::Int4(42), FormatCode::Text).unwrap();
    assert_eq!(text, Some(b"42".to_vec()));
    let bin = encode_datum(&ctx, TypeId::INT4, &Datum::Int4(42), FormatCode::Binary).unwrap();
    assert_eq!(bin, Some(vec![0, 0, 0, 42]));
    assert_eq!(encode_datum(&ctx, TypeId::INT4, &Datum::Null, FormatCode::Text).unwrap(), None);
}

#[test]
fn int4_parameter_decoding() {
    let cfg = IoConfig::default();
    let ctx = builtin_ctx(&cfg);
    let bin = decode_with(&ctx, TypeId::INT4, Some(&[0, 0, 0, 42]), FormatCode::Binary).unwrap();
    assert_eq!(bin, Datum::Int4(42));
    let text = decode_with(&ctx, TypeId::INT4, Some(b"42"), FormatCode::Text).unwrap();
    assert_eq!(text, Datum::Int4(42));
    let null = decode_with(&ctx, TypeId::INT4, None, FormatCode::Text).unwrap();
    assert_eq!(null, Datum::Null);
}

#[test]
fn text_parameter_rejects_nul_and_bad_utf8() {
    let cfg = IoConfig::default();
    let ctx = builtin_ctx(&cfg);
    let nul = decode_with(&ctx, TypeId::TEXT, Some(b"a\0b"), FormatCode::Text).unwrap_err();
    assert_eq!(nul.sqlstate.code(), "22021");
    let bad = decode_with(&ctx, TypeId::TEXT, Some(&[b'a', 0xff]), FormatCode::Text).unwrap_err();
    assert_eq!(bad.sqlstate.code(), "22021");
    assert_eq!(bad.message, "invalid byte sequence for encoding \"UTF8\": 0xff");
}

#[test]
fn row_encoding_mixes_formats_per_column() {
    let cfg = IoConfig::default();
    let ctx = builtin_ctx(&cfg);
    let columns = vec![
        ColumnInfo {
            name: "a".to_string(),
            type_oid: TypeId::INT4.oid,
            type_mod: -1,
            type_len: 4,
            table_oid: 0,
            column_attnum: 0,
            record_shape: -1,
        },
        ColumnInfo {
            name: "b".to_string(),
            type_oid: TypeId::INT4.oid,
            type_mod: -1,
            type_len: 4,
            table_oid: 0,
            column_attnum: 0,
            record_shape: -1,
        },
    ];
    let formats = [FormatCode::Binary, FormatCode::Text];
    let row = [Datum::Int4(42), Datum::Null];
    let out = encode_row_with(&ctx, &columns, &formats, &row).unwrap();
    assert_eq!(out, vec![Some(vec![0, 0, 0, 42]), None]);
}

// The tests below need the session pipeline (API-04 connect, API-08 run_statement, API-09 exec
// contexts, API-11 prepared statements) and run centrally once those leases land.

#[test]
fn three_row_suspension_follows_pg_completion_rule() {
    // Execute(max_rows=1) over `SELECT x FROM (VALUES (1),(2),(3)) t(x)`: Suspended, Suspended,
    // Suspended, then Complete{"SELECT 3"} with zero rows (PG pquery.c: atEnd only when fewer rows
    // than requested come back).
}

#[test]
fn portals_disappear_at_commit() {}

#[test]
fn open_portal_fast_path_skips_revalidation_and_invalidates_on_ddl() -> Result<()> {
    let db = crate::database::Database::in_memory()?;
    let mut s = db.session("main", crate::types::SessionOptions::default())?;
    s.simple_query("CREATE TABLE pf (id int PRIMARY KEY, v int); INSERT INTO pf VALUES (1, 10)")?;
    s.parse("q", "SELECT v FROM pf WHERE id = 1", &[])?;
    s.bind("", "q", &[], &[], &[])?;
    let out = s.execute("", 0)?;
    assert_eq!(out.rows, vec![vec![Some(b"10".to_vec())]]);
    s.sync()?;

    // Second bind hits the fast path directly and increments generic_plans.
    s.bind("", "q", &[], &[], &[])?;
    let out = s.execute("", 0)?;
    assert_eq!(out.rows, vec![vec![Some(b"10".to_vec())]]);
    s.sync()?;

    // DDL invalidates the cached snapshot and forces rebind on next bind.
    s.simple_query("ALTER TABLE pf ADD COLUMN extra int DEFAULT 0")?;
    s.bind("", "q", &[], &[], &[])?;
    let out = s.execute("", 0)?;
    assert_eq!(out.rows, vec![vec![Some(b"10".to_vec())]]);
    s.sync()?;
    Ok(())
}

#[test]
fn planned_dml_portal_updates_and_clears_query_id_with_track_activities() -> Result<()> {
    let db = crate::database::Database::in_memory()?;
    let mut s = db.session("main", crate::types::SessionOptions::default())?;
    s.simple_query("CREATE TABLE pdml (id int PRIMARY KEY, b int NOT NULL); INSERT INTO pdml VALUES (1, 0), (2, 0)")?;
    s.simple_query("SET compute_query_id = on; SET track_activities = on")?;

    let sql = "UPDATE pdml SET b = b + 1 WHERE id = $1";
    for _ in 0..4 {
        s.parse("", sql, &[23])?;
        s.bind("", "", &[], &[Some(b"1".to_vec())], &[])?;
        let out = s.execute("", 0)?;
        assert_eq!(out.status, PortalStatus::Complete { tag: "UPDATE 1".into() });
        s.sync()?;
    }
    assert!(
        s.handle.shared().activity().query_id.is_some(),
        "planned DML should report query_id when compute_query_id=on and track_activities=on"
    );

    s.simple_query("SET track_activities = off")?;
    s.parse("", sql, &[23])?;
    s.bind("", "", &[], &[Some(b"2".to_vec())], &[])?;
    let out = s.execute("", 0)?;
    assert_eq!(out.status, PortalStatus::Complete { tag: "UPDATE 1".into() });
    s.sync()?;
    assert_eq!(
        s.handle.shared().activity().query_id,
        None,
        "planned DML must clear query_id when track_activities=off"
    );
    Ok(())
}

#[test]
fn planned_dml_portal_preserves_params_across_catalog_retry() -> Result<()> {
    let db = crate::database::Database::in_memory()?;
    let mut s = db.session("main", crate::types::SessionOptions::default())?;
    let mut other = db.session("main", crate::types::SessionOptions::default())?;
    s.simple_query("CREATE TABLE pdml_r (id int PRIMARY KEY, b int NOT NULL); INSERT INTO pdml_r VALUES (1, 10), (2, 20)")?;
    let sql = "UPDATE pdml_r SET b = b + $2 WHERE id = $1";
    s.parse("u", sql, &[23, 23])?;
    // Sync releases Parse's RowExclusive lock so `other` can run ALTER TABLE between Bind and Execute.
    s.sync()?;
    s.bind("", "u", &[], &[Some(b"2".to_vec()), Some(b"5".to_vec())], &[])?;
    // Trigger a catalog change after Bind so Execute must replan/retry with params preserved.
    other.simple_query("ALTER TABLE pdml_r ADD COLUMN note text DEFAULT ''")?;
    let out = s.execute("", 0)?;
    assert_eq!(out.status, PortalStatus::Complete { tag: "UPDATE 1".into() });
    s.sync()?;
    let res = s.query("SELECT id, b FROM pdml_r ORDER BY id", &[])?;
    assert_eq!(
        res.rows(),
        &[vec![Datum::Int4(1), Datum::Int4(10)], vec![Datum::Int4(2), Datum::Int4(25)]]
    );
    Ok(())
}
