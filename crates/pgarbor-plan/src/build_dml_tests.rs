use super::*;
use crate::plan::ValuesScan;
use pgarbor_catalog::model::{IdentityKind, RelKind};
use pgarbor_sql::ir::{AssignTarget, Assignment, ColumnRef, Overriding, TargetColumn, TargetTable};
use pgarbor_types::Datum;

fn int4() -> TypeId {
    TypeId::of(23)
}

fn col(attnum: i16, name: &str, identity: Option<IdentityKind>) -> TargetColumn {
    TargetColumn { attnum, name: name.to_string(), ty: int4(), dropped: false, not_null: false, collation: 0, default: None, identity, generated: None }
}
fn table(columns: Vec<TargetColumn>) -> TargetTable {
    TargetTable { oid: 16400, namespace: 2200, schema: "public".to_string(), name: "t".to_string(), kind: RelKind::Table, columns, checks: Vec::new(), wco: Vec::new(), check_as: None, requires: Vec::new() }
}
fn colref(rt: u32, attnum: i16) -> ColumnRef { ColumnRef { levels_up: 0, rt_index: rt, attnum, pos: 0 } }

#[test]
fn remap_maps_target_columns_to_row_slots() {
    let e = BoundExpr::column(0, 1, 2, int4());
    let mapped = remap_columns(e, &|c: &ColumnRef| target_slot(c, 1, 3)).unwrap();
    assert_eq!(mapped, BoundExpr::input_ref(1, int4()));
}

#[test]
fn update_input_places_from_columns_after_rowid() {
    // Target t(a, b) (ncols = 2); FROM u(d, e) contributes Column(rt 2, attnum 1) and (rt 2, attnum 2).
    let from_vars = vec![BoundExpr::column(0, 2, 1, int4()), BoundExpr::column(0, 2, 2, int4())];
    assert_eq!(dml_input_slot(&colref(1, 2), 1, 2, &from_vars).unwrap(), 1);
    assert_eq!(dml_input_slot(&colref(2, 2), 1, 2, &from_vars).unwrap(), 4);
    // RETURNING drops the rowid slot: the same FROM column is extra column 1 -> slot ncols + 1.
    assert_eq!(dml_returning_slot(&colref(2, 2), 1, 2, &from_vars, &[]).unwrap(), 3);
}

#[test]
fn update_of_identity_always_requires_default() {
    let t = table(vec![col(1, "id", Some(IdentityKind::Always)), col(2, "b", None)]);
    let a = Assignment {
        targets: vec![AssignTarget { attnum: 1, name: "id".to_string(), ty: int4() }],
        value: BoundExpr::constant(Datum::Int4(5), int4()),
    };
    let err = check_update_targets(&t, &[a]).unwrap_err();
    assert_eq!(err.sqlstate.0, *b"428C9");
    assert_eq!(err.message, "column \"id\" can only be updated to DEFAULT");
}

#[test]
fn update_to_default_of_identity_column_is_allowed() {
    let t = table(vec![col(1, "id", Some(IdentityKind::Always))]);
    let a = Assignment {
        targets: vec![AssignTarget { attnum: 1, name: "id".to_string(), ty: int4() }],
        value: BoundExpr::new(ExprKind::SetToDefault { attnum: 1 }, int4()),
    };
    assert!(check_update_targets(&t, &[a]).is_ok());
}

#[test]
fn insert_select_rejects_identity_always_without_override() {
    let t = table(vec![col(1, "id", Some(IdentityKind::Always))]);
    let err = check_query_insert(&t, &[1], None).unwrap_err();
    assert_eq!(err.sqlstate.0, *b"428C9");
    assert!(check_query_insert(&t, &[1], Some(Overriding::System)).is_ok());
}

#[test]
fn conflict_layout_is_existing_then_excluded() {
    assert_eq!(conflict_slot(&colref(1, 2), 2, 3, &[]).unwrap(), 1);
    assert_eq!(conflict_slot(&colref(2, 2), 2, 3, &[]).unwrap(), 4);
    assert!(conflict_slot(&colref(3, 1), 2, 3, &[]).is_err());
}

#[test]
fn level_names_keeps_values_alias_as_star_values() {
    let entry = RangeEntry {
        kind: RangeKind::Values {
            values: pgarbor_sql::ir::BoundValues {
                rows: vec![vec![BoundExpr::null(TypeId::TEXT)]],
                types: vec![TypeId::TEXT],
            },
        },
        alias: "v".to_string(),
        columns: vec![pgarbor_sql::ir::RangeColumn {
            name: "person".to_string(),
            ty: TypeId::TEXT,
            dropped: false,
            mark: Default::default(),
        }],
        lateral: false,
        visible: true,
        written_alias: true,
        access: pgarbor_sql::ir::AccessNeeded::default(),
    };
    assert_eq!(level_names(&[entry]), vec![("*VALUES*".to_string(), vec!["column1".to_string()])]);
}

#[test]
fn from_base_tables_carry_rowid_and_inherited_tableoid() -> Result<()> {
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
    use pgarbor_catalog::model::Persistence;

    let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let mk_table = |name: &str, inherits: Vec<Oid>| CreateTableSpec {
        namespace: 2200,
        name: name.to_string(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("a", int4())],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits,
        extra: Default::default(),
    };
    let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
        t.create_table(&mk_table("parent_t", vec![])).map(|_| ())
    })?;
    let parent_oid = env
        .snapshot()
        .user_relations()
        .find(|r| r.name == "parent_t")
        .map(|r| r.oid)
        .ok_or_else(|| PgError::internal("missing parent_t"))?;
    let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| t.create_table(&mk_table("child_t", vec![parent_oid])).map(|_| ()))?;
    let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| t.create_table(&mk_table("plain_t", vec![])).map(|_| ()))?;
    let oid_of = |name: &str| {
        env.snapshot()
            .user_relations()
            .find(|r| r.name == name)
            .map(|r| r.oid)
            .ok_or_else(|| PgError::internal(format!("missing {name}")))
    };
    let parent_oid = oid_of("parent_t")?;
    let plain_oid = oid_of("plain_t")?;
    let rel_entry = |oid: Oid, name: &str, alias: &str| RangeEntry {
        kind: RangeKind::Relation {
            oid,
            schema: "public".to_string(),
            name: name.to_string(),
            rel_kind: RelKind::Table,
            only: false,
            pseudo: None,
            sample: None,
        },
        alias: alias.to_string(),
        columns: Vec::new(),
        lateral: false,
        visible: true,
        written_alias: false,
        access: pgarbor_sql::ir::AccessNeeded::default(),
    };
    let entries = vec![
        rel_entry(parent_oid, "parent_t", "p1"),
        rel_entry(parent_oid, "parent_t", "p2"),
        rel_entry(plain_oid, "plain_t", "j1"),
    ];
    let ctx = crate::context::PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: crate::context::PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let st = PlannerState::new(&ctx);
    let extras = input_extras(&st, &entries, 1, &[FromItem::Range(2), FromItem::Range(3)], &[], &[])?;
    assert!(extras.rowid.contains(&1));
    assert!(extras.rowid.contains(&2));
    assert!(extras.rowid.contains(&3));
    assert!(extras.identity.contains(&(1, TABLEOID_ATTNUM)));
    assert!(extras.identity.contains(&(2, TABLEOID_ATTNUM)));
    assert!(!extras.identity.contains(&(3, TABLEOID_ATTNUM)));
    Ok(())
}

#[test]
fn propagate_view_rowmarks_wires_join_ctid_and_tableoid_through_project() {
    let f1 = BoundExpr::column(0, 1, 1, int4());
    let foo_oid = BoundExpr::column(0, 1, TABLEOID_ATTNUM, TypeId::OID);
    let foo_ctid = BoundExpr::column(0, 1, planner::ROWID_ATTNUM, TypeId::TID);
    let j_other = BoundExpr::column(0, 2, 2, int4());
    let j_ctid = BoundExpr::column(0, 2, planner::ROWID_ATTNUM, TypeId::TID);
    let mut hj = PlanNode::new(
        NodeKind::HashJoin(Box::new(crate::plan::HashJoinNode {
            join_type: JoinType::Inner,
            inner_unique: false,
            outer: PlanNode::new(NodeKind::ValuesScan(ValuesScan::new(Vec::new(), None)), Vec::new()),
            inner: PlanNode::new(NodeKind::ValuesScan(ValuesScan::new(Vec::new(), None)), Vec::new()),
            outer_keys: Vec::new(),
            inner_keys: Vec::new(),
            eq_ops: Vec::new(),
            qual: None,
            parallel: false,
        })),
        Vec::new(),
    );
    hj.vars = vec![j_other.clone(), j_ctid.clone(), f1.clone(), foo_ctid.clone(), foo_oid.clone()];
    let mut proj = PlanNode::new(
        NodeKind::Project(Box::new(ProjectNode::new(
            hj,
            vec![BoundExpr::input_ref(2, int4()), BoundExpr::input_ref(0, int4())],
        ))),
        vec![OutCol { name: "f1".into(), ty: int4() }, OutCol { name: "other".into(), ty: int4() }],
    );
    proj.vars = vec![f1, j_other];
    let mut rowmarks = Vec::new();
    propagate_view_rowmarks(&mut proj, &mut rowmarks);
    assert_eq!(rowmarks, vec![foo_ctid, j_ctid, foo_oid]);
    assert_eq!(proj.vars.len(), 5);
    assert_eq!(proj.out.len(), 5);
}

#[test]
fn wave14_14b_swap_update_rts_swaps_target_and_old() {
    let e1 = pgarbor_sql::ir::RangeEntry {
        kind: RangeKind::Relation { oid: 42, schema: "pg_temp".into(), name: "foo".into(), rel_kind: RelKind::Table, pseudo: None, sample: None, only: false },
        alias: "foo_target".into(), columns: Vec::new(), lateral: false, visible: true, written_alias: false, access: Default::default(),
    };
    let mut e2 = e1.clone();
    e2.alias = "foo_old".into();
    let mut upd = BoundUpdate {
        target: table(vec![col(1, "f1", None)]), target_rt: 1, range_table: vec![e1, e2], ctes: Vec::new(),
        from: vec![FromItem::Range(2)], assignments: Vec::new(), policies: Vec::new(),
        where_: Some(BoundExpr::column(0, 1, 1, int4())),
        returning: vec![TargetEntry { expr: BoundExpr::column(0, 2, 1, int4()), name: "old_f1".into(), junk: false, origin: None }],
        old_rt: 2, new_rt: 1,
    };
    swap_update_rts(&mut upd, 1, 2).unwrap();
    assert_eq!((upd.target_rt, upd.old_rt, upd.new_rt), (2, 1, 2));
    assert_eq!(upd.from, vec![FromItem::Range(1)]);
    assert_eq!((upd.range_table[0].alias.as_str(), upd.range_table[1].alias.as_str()), ("foo_old", "foo_target"));
    assert_eq!(upd.where_, Some(BoundExpr::column(0, 2, 1, int4())));
    assert_eq!(upd.returning[0].expr, BoundExpr::column(0, 1, 1, int4()));
}

#[test]
fn dml_phv_update_from_and_delete_using() -> Result<()> {
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
    use pgarbor_catalog::model::Persistence;
    let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let mk = |name: &str| CreateTableSpec { namespace: 2200, name: name.into(), owner: 10, kind: RelKind::Table, persistence: Persistence::Permanent, columns: vec![ColumnSpec::new("k", int4()), ColumnSpec::new("v", int4())], constraints: Vec::new(), options: Vec::new(), if_not_exists: false, inherits: Vec::new(), extra: Default::default() };
    let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| { t.create_table(&mk("t"))?; t.create_table(&mk("a"))?; t.create_table(&mk("b"))?; Ok(()) })?;
    let plan_sql = |sql: &str| -> Result<crate::plan::Plan> {
        let stmts = pgarbor_sql::parse(sql)?;
        let bctx = pgarbor_sql::BindContext { env: &env, session: pgarbor_sql::BindSession { database: "postgres".into() }, io_config: pgarbor_types::IoConfig::default(), statement_timestamp: 0, declared_params: Vec::new(), transform_null_equals: false };
        let bound = pgarbor_sql::bind(&stmts[0], &bctx)?;
        let pctx = crate::context::PlanContext { env: &env, param_types: Vec::new(), param_values: None, options: crate::context::PlanOptions::default(), rows_written: None, notices: Default::default(), functions: Default::default() };
        crate::plan(&bound.statement, &pctx)
    };
    let u = plan_sql("UPDATE t SET v = s.c FROM a LEFT JOIN (SELECT k, 1 AS c FROM b) s ON a.k = s.k WHERE t.k = a.k RETURNING s.c")?;
    assert!(u.kind == PlanKind::Update && u.output.len() == 1);
    let d = plan_sql("DELETE FROM t USING a LEFT JOIN (SELECT k, coalesce(v, 0) AS c FROM b) s ON a.k = s.k WHERE t.k = a.k AND s.c IS NULL RETURNING s.c")?;
    assert!(d.kind == PlanKind::Delete && d.output.len() == 1);
    let (eo, es) = (pgarbor_sql::ir::ExplainOptions::default(), crate::explain_fmt::ExplainSession::default());
    let (u_exp, d_exp) = (crate::explain::explain_plan(&u, &eo, &es)?.join("\n"), crate::explain::explain_plan(&d, &eo, &es)?.join("\n"));
    assert!((u_exp.contains("Left Join") || u_exp.contains("Right Join")) && (d_exp.contains("Left Join") || d_exp.contains("Right Join")), "{u_exp}\n---\n{d_exp}");
    Ok(())
}
