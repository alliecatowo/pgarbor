use std::cell::Cell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use pgarbor_catalog::ddl::spec::CreateTableSpec;
use pgarbor_catalog::model::{ObjClass, Persistence, RelKind};
use pgarbor_catalog::{CatalogCache, CatalogEnv, ObjectAddress, SearchPath};
use pgarbor_common::{Oid, Result};
use pgarbor_core::locks::LockMode;
use pgarbor_core::{Engine, EngineOptions, SessionRequest, TxnKind, TxnOptions, WaitPolicy};
use pgarbor_sql::ir::{BoundVacuum, VacuumTarget};
use pgarbor_types::IoConfig;

use super::exec_vacuum;
use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
use crate::ddl_driver::{run_ddl, with_parallel_ddl};

fn temp_engine(label: &str) -> (PathBuf, std::sync::Arc<Engine>) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("pgarbor-analyze-par-{label}-{}-{id}.pga", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let engine = Engine::create(&path, &EngineOptions::default()).unwrap();
    (path, engine)
}

fn bootstrap(engine: &std::sync::Arc<Engine>, sess: &pgarbor_core::SessionHandle) -> Result<CatalogEnv> {
    let mut txn = engine.begin(sess, &TxnOptions::default())?;
    txn.begin_statement()?;
    let mut kv = txn.kv("BOOTSTRAP");
    pgarbor_catalog::persist::bootstrap(&mut kv)?;
    let snap = CatalogCache::with_capacity(4).snapshot(&kv)?;
    txn.commit()?;
    CatalogEnv::new(snap, &SearchPath::default(), pgarbor_catalog::builtin::BOOTSTRAP_SUPERUSER)
}

fn table_spec(owner: Oid, name: &str, inherits: Vec<Oid>) -> CreateTableSpec {
    CreateTableSpec {
        namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE,
        name: name.to_string(),
        owner,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: Vec::new(),
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits,
        extra: Default::default(),
    }
}

fn analyze_spec(relation: Oid) -> BoundVacuum {
    BoundVacuum {
        vacuum: false,
        analyze: true,
        full: false,
        skip_locked: false,
        only_database_stats: false,
        freeze: false,
        skip_database_stats: false,
        process_main: true,
        process_toast: true,
        truncate: None,
        index_cleanup: None,
        parallel_workers: 0,
        verbose: None,
        targets: vec![VacuumTarget { relation, only: false, columns: Vec::new() }],
    }
}

fn create_stale_parent(cx: &mut ExecContext, owner: Oid, prefix: &str) -> Result<Oid> {
    let p_spec = table_spec(owner, &format!("{prefix}_p"), Vec::new());
    let (p_created, _) = with_parallel_ddl(cx, true, |cx| run_ddl(cx, |d| d.create_table(&p_spec)))?;
    let parent = p_created.unwrap().table;
    let c_spec = table_spec(owner, &format!("{prefix}_c"), vec![parent]);
    let (c_created, _) = with_parallel_ddl(cx, true, |cx| run_ddl(cx, |d| d.create_table(&c_spec)))?;
    let child = c_created.unwrap().table;
    with_parallel_ddl(cx, true, |cx| {
        run_ddl(cx, |d| d.drop_quietly(&[ObjectAddress::new(ObjClass::Relation, child)]))
    })?;
    assert!(cx.se.env.snapshot().has_stale_class_flags(parent));
    assert!(cx.se.env.snapshot().relation(parent).unwrap().had_subclass);
    Ok(parent)
}

#[test]
fn own_table_clears_sticky_flags_while_other_holds_for_share() -> Result<()> {
    let (path, engine) = temp_engine("own-share");
    let res = (|| -> Result<()> {
        let s1 = engine.attach_session(&SessionRequest::embedded("main"))?;
        let s2 = engine.attach_session(&SessionRequest::embedded("main"))?;
        let env = bootstrap(&engine, &s1)?;
        let owner = env.current_user();
        let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));

        let mut t1 = engine.begin(&s1, &TxnOptions { kind: TxnKind::Explicit, ..TxnOptions::default() })?;
        t1.begin_statement()?;
        let (parent, after_ddl) = {
            let mut kv1 = t1.kv("DDL");
            let mut cx1 = ExecContext::new(&mut kv1, SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0));
            let parent = create_stale_parent(&mut cx1, owner, "past_inh")?;
            (parent, cx1.se.env.clone())
        };

        // Another session holds ForShare on cat:version (concurrent parallel DDL).
        let mut t2 = engine.begin(&s2, &TxnOptions { kind: TxnKind::Explicit, ..TxnOptions::default() })?;
        t2.begin_statement()?;
        t2.lock_key(&pgarbor_catalog::ddl_lock_key(), LockMode::ForShare, WaitPolicy::Block)?;

        t1.begin_statement()?;
        {
            let mut kv1 = t1.kv("ANALYZE");
            let mut cx1 = ExecContext::new(&mut kv1, SessionEnv::new(after_ddl, IoConfig::default(), &guc, &services, &rng, 0, 0));
            exec_vacuum(&mut cx1, &analyze_spec(parent))?;
            assert!(!cx1.se.env.snapshot().relation(parent).unwrap().had_subclass);
            assert!(!cx1.se.env.snapshot().has_stale_class_flags(parent));
        }
        t2.rollback()?;
        t1.rollback()?;
        Ok(())
    })();
    drop(engine);
    let _ = std::fs::remove_file(&path);
    res
}

#[test]
fn committed_table_shares_for_share_and_skips_for_update() -> Result<()> {
    let (path, engine) = temp_engine("committed");
    let res = (|| -> Result<()> {
        let s1 = engine.attach_session(&SessionRequest::embedded("main"))?;
        let s2 = engine.attach_session(&SessionRequest::embedded("main"))?;
        let env = bootstrap(&engine, &s1)?;
        let owner = env.current_user();
        let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));

        let mut t_setup = engine.begin(&s1, &TxnOptions::default())?;
        t_setup.begin_statement()?;
        let (parent, committed_env) = {
            let mut kv = t_setup.kv("DDL");
            let mut cx = ExecContext::new(&mut kv, SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0));
            let parent = create_stale_parent(&mut cx, owner, "comm_inh")?;
            (parent, cx.se.env.clone())
        };
        t_setup.commit()?;

        // While another session holds ForUpdate (exclusive), ANALYZE skips clearing flags without blocking.
        let mut t_excl = engine.begin(&s2, &TxnOptions { kind: TxnKind::Explicit, ..TxnOptions::default() })?;
        t_excl.begin_statement()?;
        t_excl.lock_key(&pgarbor_catalog::ddl_lock_key(), LockMode::ForUpdate, WaitPolicy::Block)?;
        let mut t_an1 = engine.begin(&s1, &TxnOptions::default())?;
        t_an1.begin_statement()?;
        {
            let mut kv = t_an1.kv("ANALYZE");
            let mut cx = ExecContext::new(&mut kv, SessionEnv::new(committed_env.clone(), IoConfig::default(), &guc, &services, &rng, 0, 0));
            exec_vacuum(&mut cx, &analyze_spec(parent))?;
            assert!(cx.se.env.snapshot().relation(parent).unwrap().had_subclass);
        }
        t_an1.rollback()?;
        t_excl.rollback()?;

        // While another session holds ForShare (parallel DDL), ANALYZE shares it and clears flags.
        let mut t_shr = engine.begin(&s2, &TxnOptions { kind: TxnKind::Explicit, ..TxnOptions::default() })?;
        t_shr.begin_statement()?;
        t_shr.lock_key(&pgarbor_catalog::ddl_lock_key(), LockMode::ForShare, WaitPolicy::Block)?;
        let mut t_an2 = engine.begin(&s1, &TxnOptions::default())?;
        t_an2.begin_statement()?;
        {
            let mut kv = t_an2.kv("ANALYZE");
            let mut cx = ExecContext::new(&mut kv, SessionEnv::new(committed_env, IoConfig::default(), &guc, &services, &rng, 0, 0));
            exec_vacuum(&mut cx, &analyze_spec(parent))?;
            assert!(!cx.se.env.snapshot().relation(parent).unwrap().had_subclass);
            assert!(!cx.se.env.snapshot().has_stale_class_flags(parent));
        }
        t_an2.commit()?;
        t_shr.rollback()?;
        Ok(())
    })();
    drop(engine);
    let _ = std::fs::remove_file(&path);
    res
}

#[test]
fn own_table_clears_sticky_flags_after_other_committed_parallel_ddl() -> Result<()> {
    let (path, engine) = temp_engine("own-moved");
    let res = (|| -> Result<()> {
        let s1 = engine.attach_session(&SessionRequest::embedded("main"))?;
        let s2 = engine.attach_session(&SessionRequest::embedded("main"))?;
        let env = bootstrap(&engine, &s1)?;
        let owner = env.current_user();
        let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));

        let mut t1 = engine.begin(&s1, &TxnOptions { kind: TxnKind::Explicit, ..TxnOptions::default() })?;
        t1.begin_statement()?;
        let (parent, after_ddl) = {
            let mut kv1 = t1.kv("DDL");
            let mut cx1 = ExecContext::new(&mut kv1, SessionEnv::new(env.clone(), IoConfig::default(), &guc, &services, &rng, 0, 0));
            let parent = create_stale_parent(&mut cx1, owner, "moved_inh")?;
            (parent, cx1.se.env.clone())
        };

        // Begin ANALYZE's statement snapshot before session 2 commits parallel DDL.
        t1.begin_statement()?;

        // Session 2 runs parallel DDL and commits, advancing head cat:version.
        let mut t2 = engine.begin(&s2, &TxnOptions::default())?;
        t2.begin_statement()?;
        {
            let mut kv2 = t2.kv("DDL");
            let mut cx2 = ExecContext::new(&mut kv2, SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0));
            let other = table_spec(owner, "other_tbl", Vec::new());
            with_parallel_ddl(&mut cx2, true, |cx| run_ddl(cx, |d| d.create_table(&other)))?;
        }
        t2.commit()?;

        {
            let mut kv1 = t1.kv("ANALYZE");
            let mut cx1 = ExecContext::new(&mut kv1, SessionEnv::new(after_ddl.clone(), IoConfig::default(), &guc, &services, &rng, 0, 0));
            assert!(cx1.txn.catalog_moved_on()?);
            // Even after store::store writes stats (space-1 stats row excluded from note_catalog_write and
            // own_stats_stamp_key lives in space 3 BRANCH_META), catalog_written_this_statement() stays false,
            // so lock_catalog_version returns catalog_retry() while already holding ForShare on cat:version.
            super::store::store(&mut cx1, parent, |s| s.pages = 1)?;
            let retried = with_parallel_ddl(&mut cx1, true, |cx| run_ddl(cx, move |d| d.clear_sticky_flags(parent)));
            assert!(matches!(&retried, Err(e) if crate::error::is_catalog_retry(e)), "got {retried:?}");
            assert!(cx1.se.env.snapshot().relation(parent).unwrap().had_subclass);
        }
        // Under READ COMMITTED the session retries with a renewed snapshot and reloaded catalog env.
        t1.begin_statement()?;
        {
            let mut kv1 = t1.kv("ANALYZE");
            let refreshed = CatalogCache::with_capacity(4).snapshot(&kv1)?;
            let refreshed_env = after_ddl.with_snapshot(refreshed);
            let mut cx1 = ExecContext::new(&mut kv1, SessionEnv::new(refreshed_env, IoConfig::default(), &guc, &services, &rng, 0, 0));
            assert!(!cx1.txn.catalog_moved_on()?);
            with_parallel_ddl(&mut cx1, true, |cx| run_ddl(cx, move |d| d.clear_sticky_flags(parent)))?;
            assert!(!cx1.se.env.snapshot().relation(parent).unwrap().had_subclass);
            assert!(!cx1.se.env.snapshot().has_stale_class_flags(parent));
        }
        t1.rollback()?;
        Ok(())
    })();
    drop(engine);
    let _ = std::fs::remove_file(&path);
    res
}
