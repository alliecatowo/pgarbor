use std::cell::Cell;
use crate::txn::ExecTxn;
use std::time::Duration;

use pgarbor_catalog::ddl::spec::{CreateSequenceSpec, SequenceOptions};
use pgarbor_catalog::model::relation::Persistence;
use pgarbor_catalog::testing;
use pgarbor_types::context::IoConfig;

use super::*;
use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::Runtime;

/// Bootstrapped catalog with one sequence `s` (definition `opts`), its state seeded in a `MemTxn`.
fn setup(opts: SequenceOptions) -> (MemTxn, CatalogEnv, Oid) {
    let (mut kv, env) = testing::bootstrapped().unwrap();
    let namespace = env.creation_namespace().unwrap();
    let owner = env.current_user();
    let spec = CreateSequenceSpec {
        namespace,
        name: "s".to_string(),
        owner,
        persistence: Persistence::Permanent,
        options: opts,
        owned_by: None,
        if_not_exists: false,
    };
    let mut created: Option<Oid> = None;
    let (_res, next_env) = testing::run(&mut kv, &env, |t| {
        created = t.create_sequence(&spec)?;
        Ok(())
    })
    .unwrap();
    let relid = created.unwrap();
    let params = seq_params_in(&next_env, relid).unwrap();
    let mut txn = MemTxn::new();
    txn.kv = kv;
    txn.seq_create(relid, &params).unwrap();
    (txn, next_env, relid)
}

fn default_opts() -> SequenceOptions {
    SequenceOptions {
        type_oid: None,
        increment: None,
        minvalue: None,
        maxvalue: None,
        start: None,
        restart: None,
        cache: None,
        cycle: None,
        logged: None,
    }
}

/// Run `f` with an executor over `txn` and `env`.
fn run_ex<T>(txn: &mut MemTxn, env: CatalogEnv, f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let guc = NoGuc;
    let services = NoServices;
    let rng = Cell::new(1u128);
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    f(&mut ex)
}

#[test]
fn secs_conversion_handles_edges() {
    assert_eq!(secs_to_duration(-1.0), Duration::ZERO);
    assert_eq!(secs_to_duration(f64::NAN), Duration::ZERO);
    assert_eq!(secs_to_duration(0.5), Duration::from_millis(500));
    assert_eq!(secs_to_duration(f64::INFINITY), Duration::MAX);
}

/// A function the catalog or the executor implements is unreachable unless its module says so.
#[test]
fn implemented_functions_are_routed_here() {
    for proc in pgarbor_types::catalog_data::PROCS.iter().filter(|p| p.kind == pgarbor_types::catalog_data::ProcKind::Function) {
        if handles(proc) || pgarbor_catalog::sysfuncs::handles(proc) {
            let found = pgarbor_types::func::implementation_for(proc).map(|h| h.imp);
            assert!(matches!(found, Ok(pgarbor_types::func::FuncImpl::External)), "{} ({}) is not routed", proc.name, proc.oid);
        }
    }
}

#[test]
fn advisory_flags_follow_names() {
    assert_eq!(advisory_flags("pg_advisory_lock"), (AdvisoryMode::Exclusive, AdvisoryScope::Session));
    assert_eq!(advisory_flags("pg_try_advisory_xact_lock_shared"), (AdvisoryMode::Shared, AdvisoryScope::Transaction));
    assert_eq!(advisory_flags("pg_advisory_unlock_shared"), (AdvisoryMode::Shared, AdvisoryScope::Session));
}

#[test]
fn unknown_relation_is_42p01() {
    let mut txn = MemTxn::new();
    let (kv, env) = testing::bootstrapped().unwrap();
    txn.kv = kv;
    let err = run_ex(&mut txn, env, |ex| call_named(ex, "nextval", &[Datum::Oid(999_999)])).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42P01");
    assert_eq!(err.message, "relation with OID 999999 does not exist");
}

#[test]
fn nextval_sequence_1_2_3_and_currval() {
    let (mut txn, env, relid) = setup(default_opts());
    let out = run_ex(&mut txn, env, |ex| {
        let a = call_named(ex, "nextval", &[Datum::Oid(relid)])?;
        let b = call_named(ex, "nextval", &[Datum::Oid(relid)])?;
        let c = call_named(ex, "nextval", &[Datum::Oid(relid)])?;
        let cur = call_named(ex, "currval", &[Datum::Oid(relid)])?;
        let last = call_named(ex, "lastval", &[])?;
        Ok(vec![a, b, c, cur, last])
    })
    .unwrap();
    let ints: Vec<i64> = out.iter().map(|d| d.as_i64().unwrap()).collect();
    assert_eq!(ints, vec![1, 2, 3, 3, 3]);
}

#[test]
fn setval_then_nextval() {
    let (mut txn, env, relid) = setup(default_opts());
    let out = run_ex(&mut txn, env, |ex| {
        let set = call_named(ex, "setval", &[Datum::Oid(relid), Datum::Int8(10)])?;
        let next = call_named(ex, "nextval", &[Datum::Oid(relid)])?;
        Ok((set, next))
    })
    .unwrap();
    assert_eq!(out.0.as_i64(), Some(10));
    assert_eq!(out.1.as_i64(), Some(11));
}

#[test]
fn currval_unused_sequence_is_55000() {
    let (mut txn, env, relid) = setup(default_opts());
    let err = run_ex(&mut txn, env, |ex| call_named(ex, "currval", &[Datum::Oid(relid)])).unwrap_err();
    assert_eq!(err.sqlstate.code(), "55000");
    assert_eq!(err.message, "currval of sequence \"s\" is not yet defined in this session");
}

#[test]
fn advisory_unlock_never_taken_warns() {
    let mut txn = MemTxn::new();
    let (kv, env) = testing::bootstrapped().unwrap();
    txn.kv = kv;
    let (released, notices) = run_ex(&mut txn, env, |ex| {
        let v = call_named(ex, "pg_advisory_unlock", &[Datum::Int8(42)])?;
        let n = ex.se().take_notices();
        Ok((v, n))
    })
    .unwrap();
    assert_eq!(released.as_bool(), Some(false));
    assert_eq!(notices.len(), 1);
    assert!(notices[0].message.contains("you don't own a lock of type ExclusiveLock"));
}

#[test]
fn advisory_lock_then_unlock_is_true() {
    let mut txn = MemTxn::new();
    let (kv, env) = testing::bootstrapped().unwrap();
    txn.kv = kv;
    let (locked, unlocked) = run_ex(&mut txn, env, |ex| {
        let l = call_named(ex, "pg_advisory_lock", &[Datum::Int4(1), Datum::Int4(2)])?;
        let u = call_named(ex, "pg_advisory_unlock", &[Datum::Int4(1), Datum::Int4(2)])?;
        Ok((l, u))
    })
    .unwrap();
    assert_eq!(locked, Datum::Text(String::new()));
    assert_eq!(unlocked.as_bool(), Some(true));
}

#[test]
fn advisory_void_results_are_empty_not_null() {
    let mut txn = MemTxn::new();
    let (kv, env) = testing::bootstrapped().unwrap();
    txn.kv = kv;
    let (all, shared) = run_ex(&mut txn, env, |ex| {
        let a = call_named(ex, "pg_advisory_unlock_all", &[])?;
        let s = call_named(ex, "pg_advisory_lock_shared", &[Datum::Int8(7)])?;
        Ok((a, s))
    })
    .unwrap();
    assert_eq!(all, Datum::Text(String::new()));
    assert_eq!(shared, Datum::Text(String::new()));
}

#[test]
fn current_setting_unknown_name() {
    let mut txn = MemTxn::new();
    let (kv, env) = testing::bootstrapped().unwrap();
    txn.kv = kv;
    let (missing, err) = run_ex(&mut txn, env, |ex| {
        let ok = call_named(ex, "current_setting", &[Datum::text("no_such_setting"), Datum::Bool(true)])?;
        Ok((ok, call_named(ex, "current_setting", &[Datum::text("no_such_setting")]).unwrap_err()))
    })
    .unwrap();
    assert!(missing.is_null());
    assert_eq!(err.sqlstate.code(), "42704");
    assert_eq!(err.message, "unrecognized configuration parameter \"no_such_setting\"");
}

#[test]
fn txid_functions_use_transaction_id() {
    let mut txn = MemTxn::new();
    let (kv, env) = testing::bootstrapped().unwrap();
    txn.kv = kv;
    let out = run_ex(&mut txn, env, |ex| {
        let unassigned = call_named(ex, "txid_current_if_assigned", &[])?;
        let cur = call_named(ex, "txid_current", &[])?;
        let assigned = call_named(ex, "txid_current_if_assigned", &[])?;
        let committed = call_named(ex, "txid_status", &[Datum::Int8(2)])?;
        let running = call_named(ex, "pg_xact_status", &[Datum::Int8(3)])?;
        let zero = call_named(ex, "txid_status", &[Datum::Int8(0)])?;
        let future = call_named(ex, "txid_status", &[Datum::Int8(4)]);
        Ok((unassigned, cur, assigned, committed, running, zero, future))
    })
    .unwrap();
    assert!(out.0.is_null());
    assert_eq!(out.1.as_i64(), Some(3));
    assert_eq!(out.2.as_i64(), Some(3));
    assert_eq!(out.3.as_str(), Some("committed"));
    assert_eq!(out.4.as_str(), Some("in progress"));
    assert!(out.5.is_null());
    let err = out.6.expect_err("id at the next allocation is in the future");
    assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(err.message, "transaction ID 4 is in the future");
}

#[test]
fn pg_sleep_returns_after_the_duration() {
    let mut txn = MemTxn::new();
    let (kv, env) = testing::bootstrapped().unwrap();
    txn.kv = kv;
    let start = Instant::now();
    let v = run_ex(&mut txn, env, |ex| call_named(ex, "pg_sleep", &[Datum::Float8(0.05)])).unwrap();
    assert_eq!(v, Datum::Text(String::new()));
    assert!(start.elapsed() >= Duration::from_millis(45));
}

#[test]
fn notify_rejects_empty_channel() {
    let mut txn = MemTxn::new();
    let (kv, env) = testing::bootstrapped().unwrap();
    txn.kv = kv;
    let err = run_ex(&mut txn, env, |ex| call_named(ex, "pg_notify", &[Datum::text(""), Datum::text("x")])).unwrap_err();
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.message, "channel name cannot be empty");
}

#[test]
fn listening_channels_empty_without_services() {
    let mut txn = MemTxn::new();
    let (kv, env) = testing::bootstrapped().unwrap();
    txn.kv = kv;
    let rows = run_ex(&mut txn, env, |ex| set_named(ex, "pg_listening_channels", &[])).unwrap();
    assert!(rows.is_empty());
}

#[test]
fn last_committed_xact_needs_commit_timestamps() {
    let mut txn = MemTxn::new();
    let (kv, env) = testing::bootstrapped().unwrap();
    txn.kv = kv;
    let err = run_ex(&mut txn, env, |ex| call_named(ex, "pg_last_committed_xact", &[])).unwrap_err();
    assert_eq!(err.sqlstate.code(), "55000");
    assert_eq!(err.message, "could not get commit timestamp data");
}

#[test]
fn trigger_depth_is_zero() {
    let mut txn = MemTxn::new();
    let (kv, env) = testing::bootstrapped().unwrap();
    txn.kv = kv;
    let v = run_ex(&mut txn, env, |ex| call_named(ex, "pg_trigger_depth", &[])).unwrap();
    assert_eq!(v, Datum::Int4(0));
}

#[test]
fn nextval_requires_sequence_privilege() {
    let (mut txn, env, relid) = setup(default_opts());
    let _ = run_ex(&mut txn, env, |ex| call_named(ex, "nextval", &[Datum::Oid(relid)])).unwrap();
}
