use std::cell::Cell;
use std::rc::Rc;

use pgarbor_catalog::ddl::spec::{ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateTableSpec};
use pgarbor_catalog::model::{DropBehavior, Persistence, StoredExpr};
use pgarbor_catalog::{testing, CatalogEnv, CatalogSnapshot};
use pgarbor_common::MemKv;
use pgarbor_sql::ir::ExprKind;
use pgarbor_types::context::IoConfig;

use super::expr::{StoredTextGuard, BOUND_EXPR_CACHE};
use super::*;
use crate::context::{NoGuc, NoServices};
use crate::memtxn::MemTxn;

/// CREATE TABLE `name` in the creation schema of `env`; returns its OID and the next env.
fn make_table(
    kv: &mut MemKv,
    env: &CatalogEnv,
    name: &str,
    columns: Vec<ColumnSpec>,
    constraints: Vec<ConstraintSpec>,
) -> Result<(Oid, CatalogEnv)> {
    let spec = CreateTableSpec {
        namespace: env.creation_namespace()?,
        name: name.to_string(),
        owner: env.current_user(),
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns,
        constraints,
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let mut oid = 0;
    let (_, next) = testing::run(kv, env, |t| {
        oid = t.create_table(&spec)?.map(|c| c.table).unwrap_or(0);
        Ok(())
    })?;
    Ok((oid, next))
}

fn session<'a>(env: CatalogEnv, guc: &'a NoGuc, services: &'a NoServices, rng: &'a Cell<u128>) -> SessionEnv<'a> {
    SessionEnv::new(env, IoConfig::default(), guc, services, rng, 0, 0)
}

fn pk(columns: &[&str]) -> ConstraintSpec {
    ConstraintSpec::new(ConstraintSpecKind::PrimaryKey {
        columns: columns.iter().map(|s| s.to_string()).collect(),
        include: Vec::new(),
    })
}

#[test]
fn describes_keys_and_foreign_keys() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (parent, env) = make_table(&mut kv, &env, "p", vec![ColumnSpec::new("id", TypeId::INT4)], vec![pk(&["id"])])?;
    let fk = ConstraintSpec::new(ConstraintSpecKind::ForeignKey {
        columns: vec!["pid".into()],
        ref_table: parent,
        ref_columns: Vec::new(),
        on_update: FkAction::NoAction,
        on_delete: FkAction::NoAction,
        match_type: FkMatch::Simple,
        delete_set_columns: Vec::new(),
    });
    let (child, env) = make_table(
        &mut kv,
        &env,
        "c",
        vec![
            ColumnSpec::new("a", TypeId::INT4),
            ColumnSpec::new("b", TypeId::TEXT),
            ColumnSpec::new("pid", TypeId::INT4),
        ],
        vec![pk(&["a"]), fk],
    )?;
    let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
    let se = session(env, &guc, &services, &rng);

    let td = build_table_desc(&se, child)?;
    assert_eq!(td.schema, "public");
    assert_eq!(td.name, "c");
    assert_eq!(td.ncols(), 3);
    assert_eq!(td.indexes.len(), 1);
    let pk_idx = td.primary_index().expect("primary key index");
    assert!(pk_idx.primary && pk_idx.unique);
    assert_eq!(pk_idx.keys[0].column, Some(1));
    assert_eq!(pk_idx.key_cols.len(), 1);
    assert!(pk_idx.constraint.is_some());
    assert_eq!(td.fks_out.len(), 1);
    let fk_out = &td.fks_out[0];
    assert_eq!((fk_out.fk_table_name.as_str(), fk_out.ref_table_name.as_str()), ("c", "p"));
    assert_eq!(fk_out.cols, vec![3]);
    assert_eq!(fk_out.ref_cols, vec![1]);
    assert_eq!(fk_out.ref_table, parent);
    assert!(td.fks_in.is_empty());

    let pd = build_table_desc(&se, parent)?;
    assert_eq!(pd.fks_in.len(), 1);
    assert_eq!(pd.fks_in[0].name, fk_out.name);
    assert_eq!(pd.fks_in[0].fk_table_name, "c");
    assert!(pd.fks_out.is_empty());
    assert!(pd.checks.is_empty());
    Ok(())
}

#[test]
fn primary_index_is_listed_before_other_unique_indexes() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let unique = ConstraintSpec::new(ConstraintSpecKind::Unique {
        columns: vec!["b".into()],
        include: Vec::new(),
        nulls_not_distinct: false,
    });
    let (t, env) = make_table(
        &mut kv,
        &env,
        "t",
        vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::TEXT)],
        vec![unique, pk(&["a"])],
    )?;
    let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
    let se = session(env, &guc, &services, &rng);
    let td = build_table_desc(&se, t)?;
    assert_eq!(td.indexes.len(), 2);
    assert!(td.indexes[0].primary);
    assert!(td.indexes[1].unique && !td.indexes[1].primary);
    assert_eq!(td.indexes[1].keys[0].column, Some(2));
    Ok(())
}

#[test]
fn missing_values_and_dropped_slots() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (t, env) = make_table(
        &mut kv,
        &env,
        "t",
        vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("gone", TypeId::TEXT)],
        Vec::new(),
    )?;
    let mut added = ColumnSpec::new("b", TypeId::INT4);
    added.default = Some(StoredExpr::new("5"));
    added.fast_default = Some("5".into());
    let (_, env) = testing::run(&mut kv, &env, |x| x.add_column(t, &added, false).map(|_| ()))?;
    let (_, env) = testing::run(&mut kv, &env, |x| x.drop_column(t, "gone", DropBehavior::Restrict, false).map(|_| ()))?;
    let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
    let se = session(env, &guc, &services, &rng);

    let td = build_table_desc(&se, t)?;
    assert_eq!(td.ncols(), 3);
    assert!(td.cols[1].dropped);
    assert!(td.cols[0].missing.is_none());
    assert_eq!(td.cols[2].missing, Some(Datum::Int4(5)));
    // A stored row written before ADD COLUMN has one value: the dropped slot is NULL, `b` = 5.
    assert_eq!(td.complete_row(vec![Datum::Int4(1)]), vec![Datum::Int4(1), Datum::Null, Datum::Int4(5)]);
    assert_eq!(td.complete_row(vec![Datum::Int4(1), Datum::Text("x".into()), Datum::Int4(9), Datum::Null]).len(), 3);
    Ok(())
}

#[test]
fn table_desc_is_cached_per_statement() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (t, env) = make_table(&mut kv, &env, "t", vec![ColumnSpec::new("a", TypeId::INT4)], Vec::new())?;
    let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
    let se = session(env, &guc, &services, &rng);
    let mut txn = MemTxn::new();
    let cx = ExecContext::new(&mut txn, se);
    let first = table_desc(&cx, t)?;
    let second = table_desc(&cx, t)?;
    assert!(Rc::ptr_eq(&first, &second));
    assert_eq!(first.name, "t");
    assert!(table_desc(&cx, t + 100_000).is_err());
    Ok(())
}

#[test]
fn columns_become_input_refs() -> Result<()> {
    let e = columns_to_input_refs(BoundExpr::column(0, 1, 2, TypeId::INT4))?;
    assert!(matches!(e.kind, ExprKind::InputRef(1)));
    assert!(columns_to_input_refs(BoundExpr::column(1, 1, 1, TypeId::INT4)).is_err());
    assert!(columns_to_input_refs(BoundExpr::column(0, 2, 1, TypeId::INT4)).is_err());
    assert!(columns_to_input_refs(BoundExpr::column(0, 1, 0, TypeId::INT4)).is_err());
    Ok(())
}

// Needs SQL-29 (stored expression binding). Evaluating the CHECK over a row is left to EXE-31 tests.
#[test]
fn check_constraint_binds_over_row() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let check = ConstraintSpec::new(ConstraintSpecKind::Check {
        expr: StoredExpr::new("(a > 0)"),
        columns: vec!["a".into()],
        no_inherit: false,
    });
    let (t, env) = make_table(
        &mut kv,
        &env,
        "t",
        vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::TEXT)],
        vec![pk(&["a"]), check],
    )?;
    let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
    let se = session(env, &guc, &services, &rng);
    let td = build_table_desc(&se, t)?;
    assert_eq!(td.ncols(), 2);
    assert_eq!(td.primary_index().and_then(|i| i.keys[0].column), Some(1));
    assert_eq!(td.checks.len(), 1);
    assert!(td.checks[0].validated);
    assert!(td.checks[0].expr.any(&mut |e: &BoundExpr| matches!(e.kind, ExprKind::InputRef(0))));
    assert!(!td.checks[0].expr.any(&mut |e: &BoundExpr| matches!(e.kind, ExprKind::Column(_))));
    Ok(())
}

#[test]
fn bound_expr_cache_hits_and_invalidates_on_ddl_version() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (t, env) = make_table(
        &mut kv,
        &env,
        "t_ir_cache",
        vec![ColumnSpec::new("a", TypeId::INT4)],
        Vec::new(),
    )?;
    let stored = StoredExpr::new("(a > 0)");
    let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
    let se1 = session(env.clone(), &guc, &services, &rng);

    let before = BOUND_EXPR_CACHE.with(|c| {
        let st = c.borrow();
        (st.hits.get(), st.misses.get())
    });
    let _first = bind_stored_text(&se1, &stored, t)?;
    let _second = bind_stored_text(&se1, &stored, t)?;
    let after_two = BOUND_EXPR_CACHE.with(|c| {
        let st = c.borrow();
        (st.hits.get(), st.misses.get())
    });
    assert_eq!(after_two.1, before.1 + 1, "first bind should miss");
    assert_eq!(after_two.0, before.0 + 1, "second bind at same version should hit");

    // Changing stored.casts with identical SQL must miss.
    let mut altered_casts = stored.clone();
    altered_casts.casts.push(pgarbor_catalog::model::StoredCast {
        source: TypeId::INT4.oid,
        target: TypeId::INT8.oid,
        func: 0,
        context: b'i',
        method: b'b',
    });
    let _third = bind_stored_text(&se1, &altered_casts, t)?;
    let after_cast_change = BOUND_EXPR_CACHE.with(|c| c.borrow().misses.get());
    assert_eq!(after_cast_change, after_two.1 + 1, "cast change must miss");

    // Changing stored.depends_on with identical SQL must miss.
    let mut altered_deps = stored.clone();
    altered_deps.depends_on.push(pgarbor_catalog::model::ObjectAddress::relation(t));
    let _dep_miss = bind_stored_text(&se1, &altered_deps, t)?;
    let after_dep_change = BOUND_EXPR_CACHE.with(|c| c.borrow().misses.get());
    assert_eq!(after_dep_change, after_cast_change + 1, "depends_on change must miss");

    // Timestamp-sensitive SQL bypasses cache completely.
    let ts_stored = StoredExpr::new("('now'::timestamp IS NOT NULL)");
    let _ts1 = bind_stored_text(&se1, &ts_stored, t)?;
    let _ts2 = bind_stored_text(&se1, &ts_stored, t)?;
    let after_ts = BOUND_EXPR_CACHE.with(|c| {
        let st = c.borrow();
        (st.hits.get(), st.misses.get())
    });
    assert_eq!(after_ts.0, after_two.0, "timestamp-sensitive expr must not hit");
    assert_eq!(after_ts.1, after_dep_change, "timestamp-sensitive expr must bypass cache");

    // DDL version bump invalidates automatically.
    let (_, env2) = testing::run(&mut kv, &env, |x| {
        x.add_column(t, &ColumnSpec::new("b", TypeId::INT4), false).map(|_| ())
    })?;
    assert_ne!(env.snapshot().version(), env2.snapshot().version());
    let se2 = session(env2, &guc, &services, &rng);
    let _fourth = bind_stored_text(&se2, &stored, t)?;
    let after_ddl = BOUND_EXPR_CACHE.with(|c| c.borrow().misses.get());
    assert_eq!(after_ddl, after_dep_change + 1, "DDL bump must miss");
    Ok(())
}

#[test]
fn table_desc_cache_handles_ddl_io_uncommitted_rollback_and_renamed_labels() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (t, env) = make_table(
        &mut kv,
        &env,
        "t_td_cache",
        vec![ColumnSpec::new("a", TypeId::INT4)],
        Vec::new(),
    )?;
    let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
    let mut txn = MemTxn::new();

    // Hit across separate statements at the same committed version and IoConfig.
    let cx1 = ExecContext::new(&mut txn, session(env.clone(), &guc, &services, &rng));
    let d1 = table_desc(&cx1, t)?;
    let cx2 = ExecContext::new(&mut txn, session(env.clone(), &guc, &services, &rng));
    let d2 = table_desc(&cx2, t)?;
    assert!(Rc::ptr_eq(&d1, &d2), "second statement should hit TableDescCache");

    // SET DateStyle / TimeZone invalidates (different IoConfig).
    let mut io_dmy = IoConfig::default();
    io_dmy.date_order = pgarbor_types::context::DateOrder::Dmy;
    let se_dmy = SessionEnv::new(env.clone(), io_dmy, &guc, &services, &rng, 0, 0);
    let cx_dmy = ExecContext::new(&mut txn, se_dmy);
    let d_dmy = table_desc(&cx_dmy, t)?;
    assert!(!Rc::ptr_eq(&d1, &d_dmy), "DateStyle change must miss");

    let mut io_tz = IoConfig::default();
    io_tz.time_zone = pgarbor_types::context::TimeZoneSetting::Fixed { name: "+01:00".into(), secs_east: 3600 };
    let se_tz = SessionEnv::new(env.clone(), io_tz, &guc, &services, &rng, 0, 0);
    let cx_tz = ExecContext::new(&mut txn, se_tz);
    let d_tz = table_desc(&cx_tz, t)?;
    assert!(!Rc::ptr_eq(&d1, &d_tz), "TimeZone change must miss");

    // Uncommitted DDL (over != 0) bypasses TableDescCache.
    let mut uncommitted_data = env.snapshot().data().clone();
    let mut uncommitted_ver = env.snapshot().version();
    uncommitted_ver.counter += 1;
    uncommitted_ver.stamp += 10;
    uncommitted_ver.over = env.snapshot().version().stamp.max(1);
    if let Some(rel) = uncommitted_data.relations.get_mut(&t) {
        let mut tmp_col = rel.columns[0].clone();
        tmp_col.attnum = 2;
        tmp_col.name = "tmp_col".into();
        rel.columns.push(tmp_col);
    }
    let uncommitted_snap = CatalogSnapshot::build(uncommitted_ver, uncommitted_data)?;
    let uncommitted_se = session(env.with_snapshot(uncommitted_snap), &guc, &services, &rng);
    assert!(!table_desc_cacheable(&uncommitted_se, t), "over != 0 must bypass");
    let cx_unc = ExecContext::new(&mut txn, uncommitted_se);
    let d_unc = table_desc(&cx_unc, t)?;
    assert_eq!(d_unc.ncols(), 2);

    // Rollback to committed env reuses original committed descriptor (1 column).
    let cx_rb = ExecContext::new(&mut txn, session(env.clone(), &guc, &services, &rng));
    let d_rb = table_desc(&cx_rb, t)?;
    assert!(Rc::ptr_eq(&d1, &d_rb), "rollback should see original committed TableDesc");
    assert_eq!(d_rb.ncols(), 1);

    // Committed DDL bump invalidates TableDescCache.
    let (_, env2) = testing::run(&mut kv, &env, |x| {
        x.add_column(t, &ColumnSpec::new("b", TypeId::INT4), false).map(|_| ())
    })?;
    let cx_ddl = ExecContext::new(&mut txn, session(env2.clone(), &guc, &services, &rng));
    let d_ddl = table_desc(&cx_ddl, t)?;
    assert_eq!(d_ddl.ncols(), 2);
    assert!(!Rc::ptr_eq(&d1, &d_ddl));

    // Non-empty renamed_labels bypasses TableDescCache.
    let mut enum_oid = 0;
    let (_, env_enum) = testing::run(&mut kv, &env2, |x| {
        let spec = pgarbor_catalog::ddl::spec::CreateEnumSpec {
            namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE,
            name: "mood_td".into(),
            owner: env2.current_user(),
            labels: vec!["ok".into()],
        };
        enum_oid = x.create_enum(&spec)?;
        Ok(())
    })?;
    let (_, env_renamed) = testing::run(&mut kv, &env_enum, |x| {
        x.rename_enum_value(enum_oid, "ok", "good")
    })?;
    let with_renames = env_enum
        .clone()
        .with_transaction_catalog(Some(env_renamed.snapshot().clone()), true);
    assert!(!with_renames.renamed_labels().is_empty(), "renamed_labels should be non-empty");
    let se_ren = session(with_renames, &guc, &services, &rng);
    assert!(!table_desc_cacheable(&se_ren, t), "renamed_labels must bypass");
    Ok(())
}

#[test]
fn cache_keys_isolate_user_and_temp_namespace_and_prune_dead_weak_entries() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (t, env) = make_table(
        &mut kv,
        &env,
        "t_cache_iso",
        vec![ColumnSpec::new("a", TypeId::INT4)],
        Vec::new(),
    )?;
    let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
    let shapes = env.shared_record_shapes();

    // TableDescCacheKey includes current_user and temp_namespace.
    let se_u1 = session(env.clone(), &guc, &services, &rng);
    let k_u1 = table_desc_cache_key(&se_u1, &shapes, t);
    let env_u2 = CatalogEnv::with_resolved(env.snapshot().clone(), env.path().clone(), 999);
    let se_u2 = session(env_u2, &guc, &services, &rng);
    let k_u2 = table_desc_cache_key(&se_u2, &shapes, t);
    assert_ne!(k_u1, k_u2, "current_user must differentiate TableDescCacheKey");

    let path = pgarbor_catalog::SearchPath::parse("public")?;
    let env_tmp = env.clone().with_temp_namespace(pgarbor_catalog::builtin::PUBLIC_NAMESPACE, &path)?;
    let se_tmp = session(env_tmp, &guc, &services, &rng);
    let k_tmp = table_desc_cache_key(&se_tmp, &shapes, t);
    assert_eq!(k_tmp.temp_namespace, Some(pgarbor_catalog::builtin::PUBLIC_NAMESPACE));
    assert_ne!(k_u1, k_tmp, "temp_namespace must differentiate TableDescCacheKey");

    // BoundExprCache bypasses when nested inside another stored-text bind.
    let stored = StoredExpr::new("(a > 0)");
    let before = BOUND_EXPR_CACHE.with(|c| {
        let st = c.borrow();
        (st.hits.get(), st.misses.get())
    });
    {
        let _nested = StoredTextGuard::enter();
        let _ = bind_stored_text(&se_u1, &stored, t)?;
    }
    let after_nested = BOUND_EXPR_CACHE.with(|c| {
        let st = c.borrow();
        (st.hits.get(), st.misses.get())
    });
    assert_eq!(after_nested, before, "nested stored-text bind must bypass BoundExprCache");

    // BoundExprCache bypasses when renamed_labels is non-empty.
    let mut enum_oid = 0;
    let (_, env_enum) = testing::run(&mut kv, &env, |x| {
        let spec = pgarbor_catalog::ddl::spec::CreateEnumSpec {
            namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE,
            name: "mood_expr".into(),
            owner: env.current_user(),
            labels: vec!["ok".into()],
        };
        enum_oid = x.create_enum(&spec)?;
        Ok(())
    })?;
    let (_, env_renamed) = testing::run(&mut kv, &env_enum, |x| {
        x.rename_enum_value(enum_oid, "ok", "good")
    })?;
    let with_renames = env_enum
        .clone()
        .with_transaction_catalog(Some(env_renamed.snapshot().clone()), true);
    let se_ren = session(with_renames, &guc, &services, &rng);
    let _ = bind_stored_text(&se_ren, &stored, t)?;
    let after_ren = BOUND_EXPR_CACHE.with(|c| {
        let st = c.borrow();
        (st.hits.get(), st.misses.get())
    });
    assert_eq!(after_ren, before, "renamed_labels must bypass BoundExprCache");

    // Dead Weak entries are pruned before live entries are evicted.
    let mut cache = TableDescCache::new();
    let live_owner = Arc::new(RecordShapes::default());
    let dummy_desc = Rc::new(build_table_desc(&se_u1, t)?);
    let live_key = TableDescCacheKey { rel_oid: 1, ..k_u1 };
    cache.insert(live_key, Arc::downgrade(&live_owner), IoConfig::default(), Vec::new(), Rc::clone(&dummy_desc));
    for i in 0..TABLE_DESC_CACHE_MAX {
        let dead_owner = Arc::new(RecordShapes::default());
        let k = TableDescCacheKey { rel_oid: 1000 + i as Oid, ..k_u1 };
        cache.insert(k, Arc::downgrade(&dead_owner), IoConfig::default(), Vec::new(), Rc::clone(&dummy_desc));
        drop(dead_owner);
    }
    assert!(cache.get(&live_key, &live_owner, &IoConfig::default(), &[]).is_some(), "live entry must survive dead-entry pruning");
    assert!(cache.map.len() < TABLE_DESC_CACHE_MAX, "dead weak entries should be pruned");
    Ok(())
}
