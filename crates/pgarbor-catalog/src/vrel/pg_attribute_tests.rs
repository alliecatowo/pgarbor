use super::*;
use crate::vrel::ScanRequest;
use crate::ddl::spec::{ColumnSpec, CreateTableSpec};
use crate::env::CatalogEnv;
use crate::model::{Persistence, StoredExpr};
use crate::session::NullSessionInfo;
use crate::testing;
use pgarbor_common::PgError;
use pgarbor_types::IoConfig;

fn cell<'r>(schema: &SystemRel, row: &'r Row, name: &str) -> Result<&'r Datum> {
    let i = schema
        .columns
        .iter()
        .position(|c| c.name == name)
        .ok_or_else(|| PgError::internal(format!("no column {name}")))?;
    row.get(i).ok_or_else(|| PgError::internal("short row"))
}

fn table_spec(name: &str) -> CreateTableSpec {
    let mut a = ColumnSpec::new("a", TypeId::new(23, -1));
    a.default = Some(StoredExpr::new("42"));
    CreateTableSpec {
        namespace: builtin::PUBLIC_NAMESPACE,
        name: name.to_string(),
        owner: builtin::BOOTSTRAP_SUPERUSER,
        kind: crate::model::RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("id", TypeId::new(23, -1)), a, ColumnSpec::new("b", TypeId::new(25, -1))],
        constraints: vec![],
        options: vec![],
        if_not_exists: false,
        inherits: vec![],
        extra: Default::default(),
    }
}

#[test]
fn builtin_table_has_system_columns_first() -> Result<()> {
    let env = CatalogEnv::with_default_path(CatalogSnapshot::builtin_only()?);
    let session = NullSessionInfo;
    let io = IoConfig::default();
    let ctx = ScanContext { env: &env, session: &session, io_config: &io };
    let schema = PgAttribute.schema()?;
    let rel = builtin::system_rel(relid::PG_CLASS).ok_or_else(|| PgError::internal("pg_class"))?;
    let req = ScanRequest { eq: vec![(0, d::oid(relid::PG_CLASS))] };
    let rows = PgAttribute.scan(&ctx, &req)?;
    assert_eq!(rows.len(), rel.columns.len() + 6);
    assert_eq!(cell(schema, &rows[0], "attname")?, &Datum::Text("tableoid".into()));
    assert_eq!(cell(schema, &rows[0], "attnum")?, &Datum::Int2(-6));
    assert_eq!(cell(schema, &rows[5], "attname")?, &Datum::Text("ctid".into()));
    assert_eq!(cell(schema, &rows[5], "attlen")?, &Datum::Int2(6));
    assert_eq!(cell(schema, &rows[5], "attalign")?, &Datum::Char(b's'));
    assert_eq!(cell(schema, &rows[6], "attnum")?, &Datum::Int2(1));
    Ok(())
}

#[test]
fn views_have_no_system_columns() -> Result<()> {
    let env = CatalogEnv::with_default_path(CatalogSnapshot::builtin_only()?);
    let session = NullSessionInfo;
    let io = IoConfig::default();
    let ctx = ScanContext { env: &env, session: &session, io_config: &io };
    let view = builtin::SYSTEM_RELS.iter().find(|r| r.kind == b'v').ok_or_else(|| PgError::internal("no view"))?;
    let rows = PgAttribute.scan(&ctx, &ScanRequest { eq: vec![(0, d::oid(view.oid))] })?;
    assert_eq!(rows.len(), view.columns.len());
    Ok(())
}

#[test]
fn unknown_relid_has_no_rows() -> Result<()> {
    let env = CatalogEnv::with_default_path(CatalogSnapshot::builtin_only()?);
    let session = NullSessionInfo;
    let io = IoConfig::default();
    let ctx = ScanContext { env: &env, session: &session, io_config: &io };
    let rows = PgAttribute.scan(&ctx, &ScanRequest { eq: vec![(0, d::oid(999_999))] })?;
    assert!(rows.is_empty());
    Ok(())
}

#[test]
fn user_table_columns_and_defaults() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (_res, env) = testing::run(&mut kv, &env, |t| t.create_table(&table_spec("t")).map(|_| ()))?;
    let oid = env
        .snapshot()
        .class_in_namespace(builtin::PUBLIC_NAMESPACE, "t")
        .map(|c| c.oid())
        .ok_or_else(|| PgError::internal("table t missing"))?;
    let session = NullSessionInfo;
    let io = IoConfig::default();
    let ctx = ScanContext { env: &env, session: &session, io_config: &io };
    let schema = PgAttribute.schema()?;
    let rows = PgAttribute.scan(&ctx, &ScanRequest { eq: vec![(0, d::oid(oid))] })?;
    assert_eq!(rows.len(), 6 + 3);
    assert_eq!(cell(schema, &rows[6], "attname")?, &Datum::Text("id".into()));
    assert_eq!(cell(schema, &rows[8], "attname")?, &Datum::Text("b".into()));
    assert_eq!(cell(schema, &rows[8], "attlen")?, &Datum::Int2(-1));
    assert_eq!(cell(schema, &rows[8], "attstorage")?, &Datum::Char(b'x'));
    assert_eq!(cell(schema, &rows[7], "atthasdef")?, &Datum::Bool(true));
    assert_eq!(cell(schema, &rows[7], "attstattarget")?, &Datum::Null);

    let defs = PgAttrdef.scan(&ctx, &ScanRequest { eq: vec![(1, d::oid(oid))] })?;
    let ddef = PgAttrdef.schema()?;
    assert_eq!(defs.len(), 1);
    assert_eq!(cell(ddef, &defs[0], "adnum")?, &Datum::Int2(2));
    assert_eq!(cell(ddef, &defs[0], "adbin")?, &Datum::Text("42".into()));
    Ok(())
}

#[test]
fn sequence_column_attacl_exposed() -> Result<()> {
    use crate::ddl::spec::{CreateSequenceSpec, GrantSpec, GrantTarget, PrivilegeSet, SequenceOptions};
    use crate::model::{acl_mode, ObjectAddress};

    let (mut kv, env) = testing::bootstrapped()?;
    let mut seq_oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let spec = CreateSequenceSpec {
            namespace: builtin::PUBLIC_NAMESPACE,
            name: "s_attacl".into(),
            owner: builtin::BOOTSTRAP_SUPERUSER,
            persistence: Persistence::Permanent,
            options: SequenceOptions::default(),
            owned_by: None,
            if_not_exists: false,
        };
        seq_oid = t.create_sequence(&spec)?.ok_or_else(|| PgError::internal("seq missing"))?;
        t.grant_object_privileges(
            &GrantSpec {
                target: GrantTarget::Object(ObjectAddress::relation(seq_oid)),
                privileges: PrivilegeSet::Bits(acl_mode::SELECT),
                grantees: vec![0],
                grant_option: false,
                grantor: builtin::BOOTSTRAP_SUPERUSER,
                columns: vec![1],
                cascade: false,
            },
            false,
        )
    })?;
    let session = NullSessionInfo;
    let io = IoConfig::default();
    let ctx = ScanContext { env: &env, session: &session, io_config: &io };
    let schema = PgAttribute.schema()?;
    let rows = PgAttribute.scan(&ctx, &ScanRequest { eq: vec![(0, d::oid(seq_oid))] })?;
    assert_eq!(rows.len(), 6 + 3);
    let expected_sys: [(i16, &str, Oid, i16, u8, u8, bool); 6] = [
        (-6, "tableoid", 26, 4, b'i', b'p', true),
        (-5, "cmax", 29, 4, b'i', b'p', true),
        (-4, "xmax", 28, 4, b'i', b'p', true),
        (-3, "cmin", 29, 4, b'i', b'p', true),
        (-2, "xmin", 28, 4, b'i', b'p', true),
        (-1, "ctid", 27, 6, b's', b'p', false),
    ];
    for (idx, (attnum, name, typid, len, align, storage, byval)) in expected_sys.into_iter().enumerate() {
        assert_eq!(cell(schema, &rows[idx], "attnum")?, &Datum::Int2(attnum));
        assert_eq!(cell(schema, &rows[idx], "attname")?, &Datum::Text(name.into()));
        assert_eq!(cell(schema, &rows[idx], "atttypid")?, &Datum::Oid(typid));
        assert_eq!(cell(schema, &rows[idx], "attlen")?, &Datum::Int2(len));
        assert_eq!(cell(schema, &rows[idx], "attalign")?, &Datum::Char(align));
        assert_eq!(cell(schema, &rows[idx], "attstorage")?, &Datum::Char(storage));
        assert_eq!(cell(schema, &rows[idx], "attbyval")?, &Datum::Bool(byval));
        assert_eq!(cell(schema, &rows[idx], "attnotnull")?, &Datum::Bool(true));
        assert_eq!(cell(schema, &rows[idx], "attacl")?, &Datum::Null);
    }
    assert_eq!(cell(schema, &rows[6], "attnum")?, &Datum::Int2(1));
    assert_eq!(cell(schema, &rows[6], "attname")?, &Datum::Text("last_value".into()));
    assert!(matches!(cell(schema, &rows[6], "attacl")?, Datum::Array(a) if a.items.len() == 1));
    assert_eq!(cell(schema, &rows[7], "attnum")?, &Datum::Int2(2));
    assert_eq!(cell(schema, &rows[7], "attname")?, &Datum::Text("log_cnt".into()));
    assert_eq!(cell(schema, &rows[7], "attacl")?, &Datum::Null);
    assert_eq!(cell(schema, &rows[8], "attnum")?, &Datum::Int2(3));
    assert_eq!(cell(schema, &rows[8], "attname")?, &Datum::Text("is_called".into()));
    assert_eq!(cell(schema, &rows[8], "attacl")?, &Datum::Null);
    Ok(())
}
