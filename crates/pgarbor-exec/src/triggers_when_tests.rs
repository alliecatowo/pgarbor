use std::cell::Cell;

use pgarbor_catalog::builtin::PUBLIC_NAMESPACE;
use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
use pgarbor_catalog::ddl::trigger::TriggerSpec;
use pgarbor_catalog::model::{Persistence, RelKind, Trigger, TriggerEvent, TriggerTiming};
use pgarbor_catalog::{testing, CatalogEnv, StoredExpr};
use pgarbor_common::{Oid, PgError, Result, RowHeader};
use pgarbor_types::{Datum, IoConfig, TypeId};

use crate::after;
use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::rowstore;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::build_table_desc;
use crate::triggers::{before_row_computing, condition_holds};

fn setup_table() -> Result<(CatalogEnv, Oid)> {
    let (mut kv, env) = testing::bootstrapped()?;
    let mut table_oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let spec = CreateTableSpec {
            namespace: PUBLIC_NAMESPACE,
            name: "tr_when_sys".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        table_oid = t.create_table(&spec)?.ok_or_else(|| PgError::internal("no table"))?.table;
        Ok(())
    })?;
    Ok((env, table_oid))
}

fn trigger_with_when(rel: Oid, name: &str, timing: TriggerTiming, event: TriggerEvent, sql: &str) -> Trigger {
    Trigger {
        oid: 0,
        relation: rel,
        function: 1291,
        name: name.to_string(),
        events: vec![event],
        timing,
        row: true,
        columns: Vec::new(),
        args: Vec::new(),
        when: Some(StoredExpr {
            sql: sql.to_string(),
            bound: None,
            depends_on: Vec::new(),
            casts: Vec::new(),
            xml_names: Vec::new(),
            shapes: Vec::new(),
            generated_aliases: Vec::new(),
            null_const: false,
        }),
        old_table: None,
        new_table: None,
        constraint: 0,
        constraint_relation: 0,
        deferrable: false,
        initially_deferred: false,
        enabled: Default::default(),
        parent: 0,
    }
}

fn with_cx<T>(env: &CatalogEnv, txn: &mut MemTxn, f: impl FnOnce(&mut ExecContext) -> Result<T>) -> Result<T> {
    let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
    let se = SessionEnv::new(env.clone(), IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(txn, se);
    f(&mut cx)
}

#[test]
fn condition_holds_evaluates_old_and_new_system_columns() -> Result<()> {
    let (env, rel) = setup_table()?;
    let mut txn = MemTxn::new();
    let old_h = RowHeader { xmin: 42, cid: 7, xmax: 99, slot: 3, root: 3, moved: false };
    let new_h = RowHeader { xmin: 55, cid: 8, xmax: 0, slot: 5, root: 5, moved: true };
    let old_row = [Datum::Int4(1)];
    let new_row = [Datum::Int4(2)];

    let cases = [
        ("old.ctid = '(0,3)'::tid", true),
        ("old.ctid = '(0,5)'::tid", false),
        ("new.ctid = '(0,5)'::tid", true),
        ("old.ctid <> new.ctid", true),
        ("old.xmin = '42'::xid", true),
        ("old.xmin = '55'::xid", false),
        ("new.xmin = '55'::xid", true),
        ("old.cmin = '7'::cid", true),
        ("old.xmax = '99'::xid", true),
        ("new.cmax = '8'::cid", true),
    ];
    with_cx(&env, &mut txn, |cx| {
        for (sql, expected) in cases {
            let tr = trigger_with_when(rel, "tr", TriggerTiming::After, TriggerEvent::Update, sql);
            let got = condition_holds(cx, &tr, 1, Some(&old_row), Some(&new_row), [Some(old_h), Some(new_h)])?;
            assert_eq!(got, expected, "WHEN ({sql})");
        }
        let eq_table = format!("old.tableoid = {rel}::oid");
        let tr = trigger_with_when(rel, "tr", TriggerTiming::After, TriggerEvent::Update, &eq_table);
        assert!(condition_holds(cx, &tr, 1, Some(&old_row), Some(&new_row), [Some(old_h), Some(new_h)])?);
        let tr_same = trigger_with_when(rel, "tr", TriggerTiming::After, TriggerEvent::Update, "old.ctid <> new.ctid");
        assert!(!condition_holds(cx, &tr_same, 1, Some(&old_row), Some(&new_row), [Some(old_h), Some(old_h)])?);
        // None header yields NULL for heap sys cols and trigger.relation for tableoid.
        let tr_null = trigger_with_when(rel, "tr", TriggerTiming::After, TriggerEvent::Insert, "new.ctid IS NULL");
        assert!(condition_holds(cx, &tr_null, 1, None, Some(&new_row), [None, None])?);
        let tr_oid = trigger_with_when(rel, "tr", TriggerTiming::After, TriggerEvent::Insert, &format!("new.tableoid = {rel}::oid"));
        assert!(condition_holds(cx, &tr_oid, 1, None, Some(&new_row), [None, None])?);
        Ok(())
    })
}

#[test]
fn after_update_and_delete_preserve_old_header_in_when() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let mut table_oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let spec = CreateTableSpec {
            namespace: PUBLIC_NAMESPACE,
            name: "tr_after_sys".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        table_oid = t.create_table(&spec)?.unwrap().table;
        let mk = |name: &str, event: TriggerEvent, sql: &str| TriggerSpec {
            trigger: trigger_with_when(table_oid, name, TriggerTiming::After, event, sql),
            columns: Vec::new(),
            constraint_trigger: false,
            or_replace: false,
        };
        t.create_trigger(&mk("tr_upd_hit", TriggerEvent::Update, "old.xmin = '42'::xid AND new.xmin = '55'::xid AND old.ctid <> new.ctid"))?;
        t.create_trigger(&mk("tr_upd_miss", TriggerEvent::Update, "old.xmin = '55'::xid"))?;
        t.create_trigger(&mk("tr_del_hit", TriggerEvent::Delete, "old.ctid = '(0,3)'::tid AND old.xmin = '42'::xid"))?;
        t.create_trigger(&mk("tr_del_miss", TriggerEvent::Delete, "old.xmin = '99'::xid"))?;
        Ok(())
    })?;
    let mut txn = MemTxn::new();
    let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
    let se = SessionEnv::new(env.clone(), IoConfig::default(), &guc, &services, &rng, 0, 0);
    let td = build_table_desc(&se, table_oid)?;
    let old_h = RowHeader { xmin: 42, cid: 1, xmax: 55, slot: 3, root: 3, moved: false };
    let new_h = RowHeader { xmin: 55, cid: 2, xmax: 0, slot: 5, root: 5, moved: true };
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);

    // AFTER UPDATE: versions.old carries old_h, versions.new carries new_h.
    ex.rt.versions.ended(td.oid, old_h);
    ex.rt.versions.wrote(td.oid, 1, new_h);
    after::queue_row_events(&mut ex, &td, 1, Some(&[Datum::Int4(1)]), Some(&[Datum::Int4(2)]), &[], &[])?;
    assert_eq!(ex.cx.stmt.after.len(), 1);
    let fired = ex.cx.stmt.after.pop().unwrap();
    let after::AfterEvent::Trigger { trigger, .. } = fired else { panic!("expected trigger event") };
    assert_eq!(env.snapshot().triggers_of(table_oid).find(|t| t.oid == trigger).unwrap().name, "tr_upd_hit");

    // AFTER DELETE: versions.old carries old_h, versions.new is ignored (new is None).
    ex.rt.versions.next_change();
    ex.rt.versions.ended(td.oid, old_h);
    after::queue_row_events(&mut ex, &td, 1, Some(&[Datum::Int4(1)]), None, &[], &[])?;
    assert_eq!(ex.cx.stmt.after.len(), 1);
    let fired = ex.cx.stmt.after.pop().unwrap();
    let after::AfterEvent::Trigger { trigger, .. } = fired else { panic!("expected trigger event") };
    assert_eq!(env.snapshot().triggers_of(table_oid).find(|t| t.oid == trigger).unwrap().name, "tr_del_hit");
    Ok(())
}

#[test]
fn before_row_reads_old_header_from_txn() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let mut table_oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let spec = CreateTableSpec {
            namespace: PUBLIC_NAMESPACE,
            name: "tr_before_sys".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        table_oid = t.create_table(&spec)?.unwrap().table;
        // suppress_redundant_updates_trigger skips update when old == new; fires only if WHEN matches.
        t.create_trigger(&TriggerSpec {
            trigger: trigger_with_when(table_oid, "tr_skip_match", TriggerTiming::Before, TriggerEvent::Update, "old.xmin = '42'::xid AND old.ctid = '(0,3)'::tid"),
            columns: Vec::new(),
            constraint_trigger: false,
            or_replace: false,
        })?;
        Ok(())
    })?;
    let mut txn = MemTxn::new();
    let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
    let se = SessionEnv::new(env.clone(), IoConfig::default(), &guc, &services, &rng, 0, 0);
    let td = build_table_desc(&se, table_oid)?;
    let row = vec![Datum::Int4(7)];
    let mut bytes = Vec::new();
    RowHeader::new(42, 1, 3).encode(1, &mut bytes);
    bytes.extend(rowstore::encode_row(&td, &row)?);
    let mut cx = ExecContext::new(&mut txn, se);
    cx.txn.put(&rowstore::row_key(table_oid, 1), &bytes)?;

    // Matching old_header fires suppress_redundant_updates_trigger -> returns None (skipped).
    let res = before_row_computing(&mut cx, &td, TriggerEvent::Update, Some(&row), row.clone(), &[], Some(1))?;
    assert!(res.is_none());

    // Non-matching old_header skips the trigger -> returns Some(row).
    let mut other = Vec::new();
    RowHeader::new(99, 1, 3).encode(1, &mut other);
    other.extend(rowstore::encode_row(&td, &row)?);
    cx.txn.put(&rowstore::row_key(table_oid, 1), &other)?;
    let res = before_row_computing(&mut cx, &td, TriggerEvent::Update, Some(&row), row.clone(), &[], Some(1))?;
    assert_eq!(res, Some(row));
    Ok(())
}
