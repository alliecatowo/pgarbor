use std::sync::Arc;

use pgarbor_common::{PgError, Result, SqlState};

use crate::large_object::{self as lo, Meta};
use crate::model::{ObjClass, ObjectAddress, Role, SecLabelKey};
use crate::seclabel::LabelProvider;
use crate::testing;
use crate::txn::CatalogTxn;

fn provider(name: &str) -> LabelProvider {
    LabelProvider {
        name: name.into(),
        check: Arc::new(|addr, label| {
            assert_eq!(addr.class, ObjClass::LargeObject);
            assert_eq!(addr.class.classid(), lo::CLASS_ID);
            if label.is_some_and(|l| l.starts_with("reject")) {
                return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "label rejected"));
            }
            Ok(())
        }),
    }
}

#[test]
fn seclabel_large_object_lifecycle_and_unlink_clears_labels() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let lo_oid = 12345;
    let low_oid = 42;
    let p = provider("lo_prov");

    // Missing large object -> 42704.
    let missing = testing::run(&mut kv, &env, |t| {
        t.security_label(&ObjectAddress::new(ObjClass::LargeObject, lo_oid), &p, Some("x"))
    })
    .unwrap_err();
    assert_eq!(missing.sqlstate, SqlState::UNDEFINED_OBJECT);
    assert_eq!(missing.message, "large object 12345 does not exist");

    // Create two large objects (one with OID < FIRST_NORMAL_OID) and a non-owner role.
    let mut role_oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        lo::put(&mut *t.store, lo_oid, Meta { owner: 10, size: 0 })?;
        lo::put(&mut *t.store, low_oid, Meta { owner: 10, size: 0 })?;
        role_oid = t.new_oid()?;
        t.put(crate::model::CatalogObject::Role(Role {
            oid: role_oid,
            name: "lo_other".into(),
            superuser: false,
            can_login: true,
            create_db: false,
            create_role: false,
            inherit: true,
            bypass_rls: false,
            replication: false,
            conn_limit: -1,
            password: None,
            valid_until: None,
            config: Vec::new(),
            superuser_config: Vec::new(),
        }))
    })?;

    // Set, replace, veto, and low-OID (< FIRST_NORMAL_OID) non-pinned check.
    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.security_label(&ObjectAddress::new(ObjClass::LargeObject, lo_oid), &p, Some("one"))?;
        t.security_label(&ObjectAddress::new(ObjClass::LargeObject, lo_oid), &p, Some("two"))?;
        t.security_label(&ObjectAddress::new(ObjClass::LargeObject, low_oid), &p, Some("low"))
    })?;
    let key = SecLabelKey {
        target: CatalogTxn::description_key_for(&ObjectAddress::new(ObjClass::LargeObject, lo_oid)).expect("key"),
        provider: "lo_prov".into(),
    };
    assert_eq!(key.target.classoid, lo::CLASS_ID);
    assert_eq!(env.snapshot().data().seclabels.get(&key).map(String::as_str), Some("two"));

    // Auditor C P1-2: pg_seclabels view exposes large object labels (objtype="large object", objname="12345").
    let session = crate::NullSessionInfo;
    let cfg = pgarbor_types::IoConfig::default();
    let ctx = crate::vrel::ScanContext { env: &env, session: &session, io_config: &cfg };
    let view_rows = crate::vrel::scan(&ctx, crate::builtin::relid::PG_SECLABELS, &crate::vrel::ScanRequest::all())?;
    assert!(view_rows.iter().any(|r| {
        matches!(r.first(), Some(pgarbor_types::Datum::Oid(o)) if *o == lo_oid)
            && matches!(r.get(1), Some(pgarbor_types::Datum::Oid(c)) if *c == lo::CLASS_ID)
            && matches!(r.get(3), Some(pgarbor_types::Datum::Text(t)) if t == "large object")
            && matches!(r.get(5), Some(pgarbor_types::Datum::Text(n)) if n == "12345")
    }), "missing LO row in pg_seclabels: {view_rows:?}");

    let vetoed = testing::run(&mut kv, &env, |t| {
        t.security_label(&ObjectAddress::new(ObjClass::LargeObject, lo_oid), &p, Some("reject-me"))
    })
    .unwrap_err();
    assert_eq!(vetoed.sqlstate, SqlState::INVALID_PARAMETER_VALUE);

    // Non-owner cannot set a security label -> 42501.
    let other_env = env.with_current_user(role_oid, &crate::search_path::SearchPath::parse("")?)?;
    let denied = testing::run(&mut kv, &other_env, |t| {
        t.security_label(&ObjectAddress::new(ObjClass::LargeObject, lo_oid), &p, Some("nope"))
    })
    .unwrap_err();
    assert_eq!(denied.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
    assert_eq!(denied.message, "must be owner of large object 12345");

    // NULL removes the label; re-add and unlink must clear security labels too.
    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.security_label(&ObjectAddress::new(ObjClass::LargeObject, lo_oid), &p, None)
    })?;
    assert!(!env.snapshot().data().seclabels.contains_key(&key));

    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.security_label(&ObjectAddress::new(ObjClass::LargeObject, lo_oid), &p, Some("before-unlink"))?;
        t.unlink_large_object(lo_oid)
    })?;
    assert!(!env.snapshot().data().seclabels.contains_key(&key));
    assert!(lo::get(&kv, lo_oid)?.is_none());

    // Low OID label is still intact.
    let low_key = SecLabelKey {
        target: CatalogTxn::description_key_for(&ObjectAddress::new(ObjClass::LargeObject, low_oid)).expect("key"),
        provider: "lo_prov".into(),
    };
    assert_eq!(env.snapshot().data().seclabels.get(&low_key).map(String::as_str), Some("low"));
    Ok(())
}
