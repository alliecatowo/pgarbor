use super::*;
use crate::vrel::ScanContext;
use crate::ddl::spec::CreateEnumSpec;
use crate::session::NullSessionInfo;
use crate::testing;
use pgarbor_types::IoConfig;

/// The named cell of a row of system relation `rel`.
fn cell<'a>(rel: Oid, row: &'a Row, name: &str) -> &'a Datum {
    let schema = builtin::system_rel(rel).expect("system relation");
    let idx = schema.columns.iter().position(|c| c.name == name).expect("column");
    &row[idx]
}

#[test]
fn builtin_int4_row() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let session = NullSessionInfo;
    let cfg = IoConfig::default();
    let ctx = ScanContext { env: &env, session: &session, io_config: &cfg };
    let rows = PgType.scan(&ctx, &ScanRequest { eq: vec![(0, Datum::Oid(23))] })?;
    assert_eq!(rows.len(), 1);
    let r = &rows[0];
    assert_eq!(cell(relid::PG_TYPE, r, "typname"), &Datum::Text("int4".into()));
    assert_eq!(cell(relid::PG_TYPE, r, "typlen"), &Datum::Int2(4));
    assert_eq!(cell(relid::PG_TYPE, r, "typbyval"), &Datum::Bool(true));
    assert_eq!(cell(relid::PG_TYPE, r, "typinput"), &Datum::Oid(regproc_oid("int4in")));
    assert_eq!(cell(relid::PG_TYPE, r, "typsubscript"), &Datum::Oid(0));
    assert_eq!(cell(relid::PG_TYPE, r, "typisdefined"), &Datum::Bool(true));
    assert_eq!(cell(relid::PG_TYPE, r, "typowner"), &Datum::Oid(builtin::BOOTSTRAP_SUPERUSER));
    Ok(())
}

#[test]
fn builtin_array_row_subscript_and_analyze() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let session = NullSessionInfo;
    let cfg = IoConfig::default();
    let ctx = ScanContext { env: &env, session: &session, io_config: &cfg };
    // _int4
    let rows = PgType.scan(&ctx, &ScanRequest { eq: vec![(0, Datum::Oid(1007))] })?;
    assert_eq!(rows.len(), 1);
    let r = &rows[0];
    assert_eq!(cell(relid::PG_TYPE, r, "typsubscript"), &Datum::Oid(6179));
    assert_eq!(cell(relid::PG_TYPE, r, "typanalyze"), &Datum::Oid(regproc_oid("array_typanalyze")));
    assert_eq!(cell(relid::PG_TYPE, r, "typelem"), &Datum::Oid(23));
    assert_eq!(cell(relid::PG_TYPE, r, "typcategory"), &Datum::Char(b'A'));
    assert_eq!(cell(relid::PG_TYPE, r, "typtype"), &Datum::Char(b'b'));
    // _record (pseudo array, category P) is still an array for subscripting
    let rec = PgType.scan(&ctx, &ScanRequest { eq: vec![(0, Datum::Oid(2287))] })?;
    assert_eq!(cell(relid::PG_TYPE, &rec[0], "typsubscript"), &Datum::Oid(6179));
    Ok(())
}

#[test]
fn unknown_type_oid_yields_no_rows() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let session = NullSessionInfo;
    let cfg = IoConfig::default();
    let ctx = ScanContext { env: &env, session: &session, io_config: &cfg };
    let rows = PgType.scan(&ctx, &ScanRequest { eq: vec![(0, Datum::Oid(999_999))] })?;
    assert!(rows.is_empty());
    Ok(())
}

#[test]
fn builtin_pg_type_row_count() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let session = NullSessionInfo;
    let cfg = IoConfig::default();
    let ctx = ScanContext { env: &env, session: &session, io_config: &cfg };
    let rows = PgType.scan(&ctx, &ScanRequest::all())?;
    // every builtin type plus the user types of a fresh bootstrap (none)
    assert_eq!(rows.len(), TYPES.len());
    assert!(rows.iter().all(|r| r.len() == 32));
    Ok(())
}

#[test]
fn user_enum_and_array_rows_and_pg_enum() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let mut mood = 0;
    let spec = CreateEnumSpec {
        namespace: builtin::PUBLIC_NAMESPACE,
        name: "mood".into(),
        owner: builtin::BOOTSTRAP_SUPERUSER,
        labels: vec!["sad".into(), "ok".into(), "happy".into()],
    };
    let (_res, env2) = testing::run(&mut kv, &env, |t| {
        mood = t.create_enum(&spec)?;
        Ok(())
    })?;
    let arr = env2.snapshot().type_obj(mood).expect("enum type").array_type;
    let session = NullSessionInfo;
    let cfg = IoConfig::default();
    let ctx = ScanContext { env: &env2, session: &session, io_config: &cfg };

    let rows = PgType.scan(&ctx, &ScanRequest { eq: vec![(0, Datum::Oid(mood))] })?;
    assert_eq!(rows.len(), 1);
    assert_eq!(cell(relid::PG_TYPE, &rows[0], "typtype"), &Datum::Char(b'e'));
    assert_eq!(cell(relid::PG_TYPE, &rows[0], "typcategory"), &Datum::Char(b'E'));

    let arows = PgType.scan(&ctx, &ScanRequest { eq: vec![(0, Datum::Oid(arr))] })?;
    assert_eq!(arows.len(), 1);
    assert_eq!(cell(relid::PG_TYPE, &arows[0], "typname"), &Datum::Text("_mood".into()));
    assert_eq!(cell(relid::PG_TYPE, &arows[0], "typelem"), &Datum::Oid(mood));
    assert_eq!(cell(relid::PG_TYPE, &arows[0], "typtype"), &Datum::Char(b'b'));
    assert_eq!(cell(relid::PG_TYPE, &arows[0], "typcategory"), &Datum::Char(b'A'));
    assert_eq!(cell(relid::PG_TYPE, &arows[0], "typsubscript"), &Datum::Oid(6179));

    let erows = PgEnum.scan(&ctx, &ScanRequest { eq: vec![(1, Datum::Oid(mood))] })?;
    assert_eq!(erows.len(), 3);
    let labels: Vec<&Datum> = erows.iter().map(|r| cell(relid::PG_ENUM, r, "enumlabel")).collect();
    assert_eq!(
        labels,
        vec![
            &Datum::Text("sad".into()),
            &Datum::Text("ok".into()),
            &Datum::Text("happy".into())
        ]
    );
    assert_eq!(cell(relid::PG_ENUM, &erows[0], "enumsortorder"), &Datum::Float4(1.0));
    assert_eq!(cell(relid::PG_ENUM, &erows[2], "enumsortorder"), &Datum::Float4(3.0));
    assert_eq!(cell(relid::PG_ENUM, &erows[0], "enumtypid"), &Datum::Oid(mood));
    Ok(())
}

#[test]
fn pg_range_rows_from_builtin_text() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let session = NullSessionInfo;
    let cfg = IoConfig::default();
    let ctx = ScanContext { env: &env, session: &session, io_config: &cfg };
    let rows = PgRange.scan(&ctx, &ScanRequest::all())?;
    assert_eq!(rows.len(), builtin::RANGES.rows.len());
    let r = &rows[0];
    assert_eq!(cell(relid::PG_RANGE, r, "rngtypid"), &Datum::Oid(3904));
    assert_eq!(cell(relid::PG_RANGE, r, "rngsubtype"), &Datum::Oid(23));
    assert_eq!(cell(relid::PG_RANGE, r, "rngmultitypid"), &Datum::Oid(4451));
    assert_eq!(
        cell(relid::PG_RANGE, r, "rngcanonical"),
        &Datum::Oid(regproc_oid("int4range_canonical"))
    );
    // "-" in a regproc column is InvalidOid
    let one = PgRange.scan(&ctx, &ScanRequest { eq: vec![(0, Datum::Oid(3906))] })?;
    assert_eq!(one.len(), 1);
    assert_eq!(cell(relid::PG_RANGE, &one[0], "rngcanonical"), &Datum::Oid(0));
    Ok(())
}

#[test]
fn regproc_oid_lookup() {
    assert_eq!(regproc_oid(""), 0);
    assert_eq!(regproc_oid("-"), 0);
    assert_eq!(regproc_oid("no_such_function_xyz"), 0);
    assert_eq!(regproc_oid("array_subscript_handler"), 6179);
}
