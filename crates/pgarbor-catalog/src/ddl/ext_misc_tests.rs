//! Tests for `ALTER EXTENSION plpgsql ADD/DROP <obj>` (CAT-EXT-08).
use super::*;
use crate::builtin::{self, relid};
use crate::ddl::spec::{ColumnSpec, CreateTableSpec};
use crate::model::{Persistence, RelKind};
use crate::snapshot::CatalogSnapshot;
use crate::testing;
use crate::vrel::{Row, ScanContext, ScanRequest};
use crate::NullSessionInfo;
use pgarbor_types::{Datum, IoConfig, TypeId};

fn scan_rel(env: &CatalogEnv, oid: Oid) -> Result<Vec<Row>> {
    let session = NullSessionInfo;
    let cfg = IoConfig::default();
    let ctx = ScanContext { env, session: &session, io_config: &cfg };
    crate::vrel::scan(&ctx, oid, &ScanRequest::all())
}

fn plpgsql_rows(env: &CatalogEnv) -> Result<Vec<Row>> {
    Ok(scan_rel(env, relid::PG_EXTENSION)?
        .into_iter()
        .filter(|r| matches!(r.get(1), Some(Datum::Text(s)) if s == "plpgsql"))
        .collect())
}

#[test]
fn alter_extension_plpgsql_add_drop_table_and_reload() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let spec = CreateTableSpec {
        namespace: builtin::PUBLIC_NAMESPACE,
        name: "plpgsql_member".into(),
        owner: builtin::BOOTSTRAP_SUPERUSER,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("id", TypeId::INT4)],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ()))?;
    let table = env.resolve_relation(None, "plpgsql_member")?.oid;
    let (rowtype, array) = env.snapshot().relation(table).map(|r| (r.rowtype, r.array_type)).expect("table");
    let obj = ExtObjRef::Address(ObjectAddress::relation(table));
    let members = [ObjectAddress::relation(table), ObjectAddress::type_(rowtype), ObjectAddress::type_(array)];

    let (_, env) = testing::run(&mut kv, &env, |t| t.alter_extension_member("plpgsql", true, &obj))?;
    assert!(members.iter().all(|m| env.snapshot().extension_member_of(m) == Some(builtin::EXTENSION_PLPGSQL)));
    assert_eq!(plpgsql_rows(&env)?.len(), 1);

    let reloaded = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    assert!(members.iter().all(|m| reloaded.snapshot().extension_member_of(m) == Some(builtin::EXTENSION_PLPGSQL)));
    assert_eq!(plpgsql_rows(&reloaded)?.len(), 1);

    let (_, env) = testing::run(&mut kv, &reloaded, |t| t.alter_extension_member("plpgsql", false, &obj))?;
    assert!(members.iter().all(|m| env.snapshot().extension_member_of(m).is_none()));
    assert_eq!(plpgsql_rows(&env)?.len(), 1);

    let reloaded = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    assert!(members.iter().all(|m| reloaded.snapshot().extension_member_of(m).is_none()));
    assert_eq!(plpgsql_rows(&reloaded)?.len(), 1);

    // Re-add and verify DROP EXTENSION plpgsql removes the added member table too.
    let (_, dropped) = testing::run(&mut kv, &reloaded, |t| {
        t.alter_extension_member("plpgsql", true, &obj)?;
        t.drop_extensions(false, &["plpgsql".into()], false)
    })?;
    assert!(dropped.snapshot().relation(table).is_none());
    assert!(plpgsql_rows(&dropped)?.is_empty());
    Ok(())
}
