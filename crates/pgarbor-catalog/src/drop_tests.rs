use super::*;
use crate::testing;
use pgarbor_common::MemKv;

const NS: Oid = 2200;
const T: Oid = 20010;
const T2: Oid = 20020;
const FK: Oid = 20030;
const V: Oid = 20040;
const V2: Oid = 20050;
const IDX: Oid = 20060;
const UQ: Oid = 20070;

fn rel(oid: Oid, name: &str, kind: RelKind, ncols: i16) -> Relation {
    let columns = (1..=ncols)
        .map(|i| Column::new(i, if i == 1 { "a" } else { "b" }, TypeId::INT4, 0))
        .collect::<Vec<_>>();
    Relation { filenode: 0,
        tablespace: 0,
        detach_pending: false, had_subclass: false, had_index: false, had_trigger: false, system_acls: Vec::new(),
        oid,
        name: name.to_string(),
        namespace: NS,
        kind,
        owner: 10,
        persistence: Persistence::Permanent,
        on_commit: Default::default(),
        columns,
        rowtype: oid + 1,
        array_type: oid + 2,
        array_type_name: None,
        options: Vec::new(),
        acl: None,
        replica_identity: ReplicaIdentity::Default,
        row_security: false,
        force_row_security: false,
        toast: None,
        policies: Vec::new(),
        rules: Vec::new(),
        foreign: None,
        view: None,
        partition_key: None,
        partition_of: None,
        of_type: None,
        access_method: 0,
        inherits: Vec::new(),
    }
}

fn view(oid: Oid, name: &str) -> Relation {
    let mut r = rel(oid, name, RelKind::View, 1);
    r.view = Some(ViewDef { query: StoredExpr::new("SELECT a FROM t"), check_option: None, populated: true });
    r
}

fn con(oid: Oid, name: &str, kind: ConstraintKind, table: Oid, columns: Vec<i16>, index: Oid) -> Constraint {
    Constraint {
        oid,
        name: name.to_string(),
        namespace: NS,
        kind,
        table,
        domain: 0,
        columns,
        index,
        deferrable: false,
        initially_deferred: false,
        validated: true,
        enforced: true,
        is_local: true,
        inh_count: 0,
        exclusion_ops: Vec::new(),
        detached: false,
        referenced_side: false,
        no_inherit: false,
        period: false,
        fk: None,
        check: if kind == ConstraintKind::Check { Some(StoredExpr::new("true")) } else { None },
        parent: 0,
        triggers: Vec::new(),
    }
}

fn index() -> Index {
    Index { checked_with: 0, filenode: 0,
        tablespace: 0,
        oid: IDX,
        name: "t_a_key".to_string(),
        namespace: NS,
        table: T,
        owner: 10,
        method: IndexMethod::Btree,
        user_am: 0,
        keys: vec![IndexKey {
            column: Some(1),
            expr: None,
            name: "a".to_string(),
            type_id: TypeId::INT4,
            collation: 0,
            expr_collation: 0,
            opclass: 1978,
            descending: false,
            nulls_first: false,
            stat_target: None,
            opclass_options: Vec::new(),
            entry_collation: 0,
        }],
        n_key_columns: 1,
        unique: true,
        nulls_not_distinct: false,
        primary: false,
        exclusion: false,
        immediate: true,
        clustered: false,
        valid: true,
        state: Default::default(),
        replident: false,
        predicate: None,
        constraint: Some(UQ),
        options: Vec::new(),
        persistence: Persistence::Permanent,
        parent: 0,
        citext_by_ctype: true,
        keys_by_opclass: true,
    }
}

/// t(a,b) with unique t_a_key (index IDX / constraint UQ), t2(a) with `t2_x_fkey` -> t.b,
/// view v over t.a and view v2 over v.
fn world() -> Result<(MemKv, CatalogEnv)> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (_res, env) = testing::run(&mut kv, &env, |t| {
        t.put(CatalogObject::Relation(rel(T, "t", RelKind::Table, 2)))?;
        t.put(CatalogObject::Relation(rel(T2, "t2", RelKind::Table, 1)))?;
        t.put(CatalogObject::Relation(view(V, "v")))?;
        t.put(CatalogObject::Relation(view(V2, "v2")))?;
        t.put(CatalogObject::Constraint(con(FK, "t2_x_fkey", ConstraintKind::Check, T2, vec![1], 0)))?;
        t.put(CatalogObject::Constraint(con(UQ, "t_a_key", ConstraintKind::Unique, T, vec![1], IDX)))?;
        t.put(CatalogObject::Index(index()))?;
        Ok(())
    })?;
    Ok((kv, env))
}

fn graph() -> DepGraph {
    let c1 = ObjectAddress::column(T, 1);
    let c2 = ObjectAddress::column(T, 2);
    let e = |dependent: ObjectAddress, referenced: ObjectAddress, deptype: DepType| DepEntry {
        dependent,
        referenced,
        deptype,
    };
    DepGraph::from_entries(vec![
        e(ObjectAddress::constraint(UQ), c1, DepType::Auto),
        e(ObjectAddress::relation(IDX), ObjectAddress::constraint(UQ), DepType::Internal),
        e(ObjectAddress::relation(V), c1, DepType::Normal),
        e(ObjectAddress::relation(V2), ObjectAddress::relation(V), DepType::Normal),
        e(ObjectAddress::constraint(FK), c2, DepType::Normal),
        e(ObjectAddress::constraint(FK), ObjectAddress::column(T2, 1), DepType::Auto),
    ])
}

fn addrs(plan: &DropPlan) -> Vec<ObjectAddress> {
    plan.items.iter().map(|i| i.address).collect()
}

#[test]
fn restrict_table_reports_dependents_in_pg_order() -> Result<()> {
    let (_kv, env) = world()?;
    let err = plan_with_graph(&env, &graph(), &[ObjectAddress::relation(T)], DropBehavior::Restrict).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
    assert_eq!(err.message, "cannot drop table t because other objects depend on it");
    assert_eq!(
        err.detail.as_deref(),
        Some(
            "constraint t2_x_fkey on table t2 depends on table t\nview v depends on table t\nview v2 depends on view v"
        )
    );
    assert_eq!(err.hint.as_deref(), Some("Use DROP ... CASCADE to drop the dependent objects too."));
    Ok(())
}

#[test]
fn cascade_table_notice_and_order() -> Result<()> {
    let (_kv, env) = world()?;
    let plan = plan_with_graph(&env, &graph(), &[ObjectAddress::relation(T)], DropBehavior::Cascade)?;
    assert_eq!(
        addrs(&plan),
        vec![
            ObjectAddress::relation(IDX),
            ObjectAddress::constraint(UQ),
            ObjectAddress::relation(V2),
            ObjectAddress::relation(V),
            ObjectAddress::constraint(FK),
            ObjectAddress::relation(T),
        ]
    );
    assert!(plan.items[5].explicit && !plan.items[0].explicit);
    assert_eq!(plan.notices.len(), 1);
    assert_eq!(plan.notices[0].message, "drop cascades to 3 other objects");
    assert_eq!(
        plan.notices[0].detail.as_deref(),
        Some("drop cascades to constraint t2_x_fkey on table t2\ndrop cascades to view v\ndrop cascades to view v2")
    );
    Ok(())
}

#[test]
fn restrict_column_reports_view_chain() -> Result<()> {
    let (_kv, env) = world()?;
    let err =
        plan_with_graph(&env, &graph(), &[ObjectAddress::column(T, 1)], DropBehavior::Restrict).unwrap_err();
    assert_eq!(err.message, "cannot drop column a of table t because other objects depend on it");
    assert_eq!(err.detail.as_deref(), Some("view v depends on column a of table t\nview v2 depends on view v"));
    Ok(())
}

#[test]
fn internal_owner_refuses_direct_index_drop() -> Result<()> {
    let (_kv, env) = world()?;
    let err = plan_with_graph(&env, &graph(), &[ObjectAddress::relation(IDX)], DropBehavior::Cascade).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
    assert_eq!(err.message, "cannot drop index t_a_key because constraint t_a_key on table t requires it");
    assert_eq!(err.hint.as_deref(), Some("You can drop constraint t_a_key on table t instead."));
    Ok(())
}

#[test]
fn dropping_owner_takes_internal_dependent_silently() -> Result<()> {
    let (_kv, env) = world()?;
    let plan = plan_with_graph(&env, &graph(), &[ObjectAddress::constraint(UQ)], DropBehavior::Restrict)?;
    assert_eq!(addrs(&plan), vec![ObjectAddress::relation(IDX), ObjectAddress::constraint(UQ)]);
    assert!(plan.notices.is_empty());
    // Both listed: the index waits for its owner and appears once.
    let both = [ObjectAddress::relation(IDX), ObjectAddress::constraint(UQ)];
    let plan = plan_with_graph(&env, &graph(), &both, DropBehavior::Restrict)?;
    assert_eq!(addrs(&plan), vec![ObjectAddress::relation(IDX), ObjectAddress::constraint(UQ)]);
    assert!(plan.items.iter().all(|i| i.explicit));
    Ok(())
}

#[test]
fn pinned_schema_is_required_by_system() -> Result<()> {
    let (_kv, env) = world()?;
    let err =
        plan_with_graph(&env, &graph(), &[ObjectAddress::namespace(11)], DropBehavior::Cascade).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
    assert_eq!(err.message, "cannot drop schema pg_catalog because it is required by the database system");
    Ok(())
}

#[test]
fn missing_target_fails() -> Result<()> {
    let (_kv, env) = world()?;
    assert!(plan_with_graph(&env, &graph(), &[ObjectAddress::relation(99999)], DropBehavior::Cascade).is_err());
    Ok(())
}

#[test]
fn duplicate_and_overlapping_targets_appear_once() -> Result<()> {
    let (_kv, env) = world()?;
    let t = ObjectAddress::relation(T);
    let plan = plan_with_graph(&env, &graph(), &[t, t], DropBehavior::Cascade)?;
    assert_eq!(plan.items.iter().filter(|i| i.address == t).count(), 1);
    // v and v2 both targets under RESTRICT: v2 is explicit, so nothing is reported.
    let both = [ObjectAddress::relation(V), ObjectAddress::relation(V2)];
    let plan = plan_with_graph(&env, &graph(), &both, DropBehavior::Restrict)?;
    assert_eq!(addrs(&plan), vec![ObjectAddress::relation(V2), ObjectAddress::relation(V)]);
    Ok(())
}

#[test]
fn several_targets_use_generic_title() -> Result<()> {
    let (_kv, env) = world()?;
    let targets = [ObjectAddress::relation(V), ObjectAddress::relation(T2)];
    let err = plan_with_graph(&env, &graph(), &targets, DropBehavior::Restrict).unwrap_err();
    assert_eq!(err.message, "cannot drop desired object(s) because other objects depend on them");
    assert_eq!(err.detail.as_deref(), Some("view v2 depends on view v"));
    Ok(())
}

#[test]
fn drop_owned_reports_the_table_and_cascades_through_its_index() -> Result<()> {
    const CHILD_FK: Oid = 20080;
    let (mut kv, env) = testing::bootstrapped()?;
    let mut owner = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        owner = t.create_role(&crate::ddl::spec::CreateRoleSpec::new("parent_owner"))?;
        let mut parent = rel(T, "parent", RelKind::Table, 1);
        parent.owner = owner;
        let mut parent_index = index();
        parent_index.owner = owner;
        let mut fk = con(CHILD_FK, "child_a_fkey", ConstraintKind::ForeignKey, T2, vec![1], IDX);
        fk.fk = Some(ForeignKey {
            ref_table: T,
            ref_columns: vec![1],
            ref_index: IDX,
            on_update: FkAction::NoAction,
            on_delete: FkAction::NoAction,
            match_type: FkMatch::Simple,
            delete_set_columns: Vec::new(),
            pf_eq_ops: vec![96],
            pp_eq_ops: vec![96],
            ff_eq_ops: vec![96],
            check_triggers: TriggerEnabled::Origin,
            action_triggers: TriggerEnabled::Origin,
            partition_check_triggers: Default::default(),
            partition_action_triggers: Default::default(),
        });
        t.put(CatalogObject::Relation(parent))?;
        t.put(CatalogObject::Relation(rel(T2, "child", RelKind::Table, 1)))?;
        t.put(CatalogObject::Constraint(con(UQ, "t_a_key", ConstraintKind::Unique, T, vec![1], IDX)))?;
        t.put(CatalogObject::Index(parent_index))?;
        t.put(CatalogObject::Constraint(fk))?;
        Ok(())
    })?;

    // Default DROP OWNED and explicit RESTRICT both use this catalog behavior.
    let err = testing::run(&mut kv, &env, |t| t.drop_owned(&[owner], DropBehavior::Restrict)).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
    assert_eq!(err.position, None);
    assert_eq!(err.message, "cannot drop table parent because other objects depend on it");
    assert_eq!(err.detail.as_deref(), Some("constraint child_a_fkey on table child depends on table parent"));
    assert_eq!(err.hint.as_deref(), Some("Use DROP ... CASCADE to drop the dependent objects too."));
    let snapshot = CatalogSnapshot::load(&kv)?;
    assert!(snapshot.relation(T).is_some());
    assert!(snapshot.index(IDX).is_some());
    assert!(snapshot.constraint(CHILD_FK).is_some());

    let (res, _) = testing::run(&mut kv, &env, |t| t.drop_owned(&[owner], DropBehavior::Cascade))?;
    assert!(res.snapshot.relation(T).is_none());
    assert!(res.snapshot.index(IDX).is_none());
    assert!(res.snapshot.constraint(UQ).is_none());
    assert!(res.snapshot.constraint(CHILD_FK).is_none());
    assert!(res.snapshot.relation(T2).is_some());
    assert_eq!(res.outcome.notices.len(), 1);
    assert_eq!(res.outcome.notices[0].message, "drop cascades to constraint child_a_fkey on table child");
    Ok(())
}

#[test]
fn apply_cascade_drop_table_removes_dependents_and_queues_data_removal() -> Result<()> {
    let (mut kv, env) = world()?;
    let (res, _env) = testing::run(&mut kv, &env, |t| {
        let env = t.env()?;
        let plan = plan_with_graph(&env, &graph(), &[ObjectAddress::relation(T)], DropBehavior::Cascade)?;
        t.apply_plan(&plan)
    })?;
    let s = &res.snapshot;
    assert!(s.relation(T).is_none() && s.relation(V).is_none() && s.relation(V2).is_none());
    assert!(s.index(IDX).is_none() && s.constraint(UQ).is_none() && s.constraint(FK).is_none());
    assert!(s.relation(T2).is_some());
    assert!(res.outcome.follow_ups.contains(&FollowUp::DropRelationData { relation: T }));
    assert!(res.outcome.follow_ups.contains(&FollowUp::DropRelationData { relation: IDX }));
    assert!(!res.outcome.follow_ups.contains(&FollowUp::DropRelationData { relation: V }));
    assert_eq!(res.outcome.dropped.len(), 6);
    assert_eq!(res.outcome.dropped_original, vec![ObjectAddress::relation(T)]);
    assert!(res.outcome.dropped_normal.contains(&ObjectAddress::relation(V)));
    assert!(!res.outcome.dropped_normal.contains(&ObjectAddress::relation(IDX)));
    assert_eq!(res.outcome.notices.len(), 1);
    Ok(())
}

#[test]
fn apply_drop_column_rewrites_slot() -> Result<()> {
    let (mut kv, env) = world()?;
    let (res, _env) = testing::run(&mut kv, &env, |t| {
        let env = t.env()?;
        let plan = plan_with_graph(&env, &graph(), &[ObjectAddress::column(T, 2)], DropBehavior::Cascade)?;
        t.apply_plan(&plan)
    })?;
    let r = res.snapshot.relation(T).expect("t survives");
    let c = &r.columns[1];
    assert!(c.dropped);
    assert_eq!(c.name, Column::dropped_name(2));
    assert_eq!(c.type_id.oid, 0);
    assert!(!r.columns[0].dropped);
    assert!(res.snapshot.constraint(FK).is_none());
    Ok(())
}

#[test]
fn apply_index_and_constraint() -> Result<()> {
    let (mut kv, env) = world()?;
    let plan = DropPlan {
        items: vec![
            DropItem { address: ObjectAddress::relation(IDX), explicit: false, normal: false },
            DropItem { address: ObjectAddress::constraint(UQ), explicit: true, normal: false },
        ],
        notices: Vec::new(),
    };
    let (res, _env) = testing::run(&mut kv, &env, |t| t.apply_plan(&plan))?;
    assert!(res.snapshot.index(IDX).is_none() && res.snapshot.constraint(UQ).is_none());
    assert_eq!(
        res.outcome.follow_ups,
        vec![FollowUp::DropRelationData { relation: IDX }, FollowUp::DropStats { function: false, oid: IDX }]
    );
    assert_eq!(res.outcome.dropped, vec![ObjectAddress::relation(IDX), ObjectAddress::constraint(UQ)]);
    Ok(())
}
