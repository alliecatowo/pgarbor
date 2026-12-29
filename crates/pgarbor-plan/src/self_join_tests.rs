use super::*;
use pgarbor_sql::ir::{LockStrength, LockWait};

fn lock(rt: u32, strength: LockStrength, wait: LockWait) -> LockingClause {
    LockingClause { of: vec![rt], strength, wait }
}

#[test]
fn same_row_mark_requires_matching_strength_and_wait() {
    assert!(same_row_mark(&[], 1, 2));
    assert!(same_row_mark(
        &[lock(1, LockStrength::Update, LockWait::Block), lock(2, LockStrength::Update, LockWait::Block)],
        1,
        2,
    ));
    assert!(same_row_mark(
        &[lock(1, LockStrength::Share, LockWait::NoWait), lock(2, LockStrength::Share, LockWait::NoWait)],
        1,
        2,
    ));
    assert!(!same_row_mark(
        &[lock(1, LockStrength::Update, LockWait::Block), lock(2, LockStrength::Share, LockWait::Block)],
        1,
        2,
    ));
    assert!(!same_row_mark(
        &[lock(1, LockStrength::Update, LockWait::Block), lock(2, LockStrength::Update, LockWait::NoWait)],
        1,
        2,
    ));
    assert!(!same_row_mark(&[lock(1, LockStrength::Update, LockWait::Block)], 1, 2));
}

#[test]
fn sj_temp_idx1_prevents_over_elimination_like_pg18() -> Result<()> {
    use pgarbor_catalog::ddl::spec::{ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateTableSpec, IndexKeySpec, IndexSpec};
    use pgarbor_catalog::model::relation::Persistence;
    use pgarbor_catalog::model::IndexMethod;
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::BoundStatement;
    use pgarbor_types::{IoConfig, TypeId};

    let key = |name: &str| IndexKeySpec {
        column: Some(name.to_string()),
        expr: None,
        expr_func_name: None,
        expr_type: None,
        opclass: None,
        opclass_options: Vec::new(),
        collation: None,
        expr_collation: 0,
        descending: false,
        sort_written: false,
        nulls_first: None,
    };
    let make_env = |with_composite: bool| -> Result<pgarbor_catalog::CatalogEnv> {
        let (mut kv, env) = testing::bootstrapped()?;
        let spec = CreateTableSpec {
            namespace: 2200,
            name: "sj".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![
                ColumnSpec::new("a", TypeId::INT4),
                ColumnSpec::new("b", TypeId::INT4),
                ColumnSpec::new("c", TypeId::INT4),
            ],
            constraints: vec![
                ConstraintSpec::new(ConstraintSpecKind::Unique { columns: vec!["a".into()], include: Vec::new(), nulls_not_distinct: false }),
                ConstraintSpec::new(ConstraintSpecKind::Unique { columns: vec!["c".into()], include: Vec::new(), nulls_not_distinct: false }),
            ],
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let table = t.create_table(&spec)?.expect("created table").table;
            if with_composite {
                let idx = IndexSpec {
                    table,
                    name: Some("sj_temp_idx1".to_string()),
                    method: IndexMethod::Btree,
                    user_am: 0,
                    unique: true,
                    keys: vec![key("a"), key("b"), key("c")],
                    include: Vec::new(),
                    predicate: None,
                    options: Vec::new(),
                    nulls_not_distinct: false,
                    if_not_exists: false,
                    concurrently: false,
                    only: false,
                    tablespace: None,
                };
                t.create_index(&idx)?;
            }
            Ok(())
        })?;
        Ok(env)
    };

    let try_remove = |env: &pgarbor_catalog::CatalogEnv, sql: &str| -> Result<bool> {
        let raw = pgarbor_sql::parse_one(sql)?;
        let bctx = BindContext {
            env,
            session: BindSession { database: "postgres".into() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let BoundStatement::Query(q) = pgarbor_sql::bind(&raw, &bctx)?.statement else {
            return Err(pgarbor_common::PgError::internal("expected query"));
        };
        let sel = q.as_select().ok_or_else(|| pgarbor_common::PgError::internal("expected select"))?;
        let pctx = crate::context::PlanContext {
            env,
            param_types: Vec::new(),
            param_values: None,
            options: crate::context::PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&pctx);
        let mut pulled = Vec::new();
        Ok(remove_self_joins(&mut st, sel, &mut pulled, &q.locking)?.is_some())
    };

    let env_with = make_env(true)?;
    // Conflicting `a` values with composite unique index sj_temp_idx1(a, b, c) checked first: keep self-join.
    assert!(!try_remove(
        &env_with,
        "SELECT * FROM sj j1, sj j2 WHERE j1.b = j2.b AND 2 = j1.a AND j1.c = 3 AND j2.a = 1 AND 3 = j2.c",
    )?);
    // Matching `a` and `c` values: eliminate self-join.
    assert!(try_remove(
        &env_with,
        "SELECT * FROM sj j1, sj j2 WHERE j1.b = j2.b AND j1.a = 2 AND j1.c = 3 AND j2.a = 2 AND 3 = j2.c",
    )?);

    let env_without = make_env(false)?;
    // Without sj_temp_idx1, sj_c_key(c) is newest and matches c = 3 on both sides: eliminate self-join.
    assert!(try_remove(
        &env_without,
        "SELECT * FROM sj j1, sj j2 WHERE j1.b = j2.b AND 2 = j1.a AND j1.c = 3 AND j2.a = 1 AND 3 = j2.c",
    )?);
    Ok(())
}

#[test]
fn natural_self_join_preserves_lower_is_not_null_before_upper_qual() -> Result<()> {
    use pgarbor_catalog::ddl::spec::{ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateTableSpec};
    use pgarbor_catalog::model::relation::Persistence;
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::BoundStatement;
    use pgarbor_types::{IoConfig, TypeId};

    let (mut kv, env) = testing::bootstrapped()?;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.create_table(&CreateTableSpec {
            namespace: 2200,
            name: "sl".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![
                ColumnSpec::new("a", TypeId::INT4),
                ColumnSpec::new("b", TypeId::INT4),
                ColumnSpec::new("c", TypeId::INT4),
                ColumnSpec::new("bool_col", TypeId::BOOL),
            ],
            constraints: vec![ConstraintSpec::new(ConstraintSpecKind::Unique {
                columns: vec!["a".into(), "b".into()],
                include: Vec::new(),
                nulls_not_distinct: false,
            })],
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        })?;
        Ok(())
    })?;

    let sql = "SELECT 1 AS c1 FROM sl sl1 LEFT JOIN (sl AS sl2 NATURAL JOIN sl AS sl3) ON sl2.bool_col LEFT JOIN sl AS sl4 ON sl2.bool_col";
    let raw = pgarbor_sql::parse_one(sql)?;
    let bctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".into() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let BoundStatement::Query(q) = pgarbor_sql::bind(&raw, &bctx)?.statement else {
        return Err(pgarbor_common::PgError::internal("expected query"));
    };
    let sel = q.as_select().ok_or_else(|| pgarbor_common::PgError::internal("expected select"))?;
    let pctx = crate::context::PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: crate::context::PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&pctx);
    let mut pulled = Vec::new();
    let rewritten = remove_self_joins(&mut st, sel, &mut pulled, &q.locking)?.expect("self join removed");
    // Navigate outer LeftJoin -> inner LeftJoin (sl1 LEFT JOIN sl3).
    let FromItem::Join(outer) = &rewritten.from[0] else { panic!("expected outer join") };
    let FromItem::Join(inner) = &outer.left else { panic!("expected inner join") };
    let quals = split_conjuncts(inner.quals.clone().expect("inner quals"));
    assert_eq!(quals.len(), 5, "expected 4 IS NOT NULL tests + bool_col, got {quals:?}");
    for (idx, expected_attnum) in [1i16, 2, 3, 4].into_iter().enumerate() {
        let ExprKind::NullTest(nt) = &quals[idx].kind else {
            panic!("qual {idx} should be NullTest, got {:?}", quals[idx]);
        };
        assert!(!nt.is_null);
        assert!(matches!(&nt.arg.kind, ExprKind::Column(c) if c.attnum == expected_attnum));
    }
    assert!(matches!(&quals[4].kind, ExprKind::Column(c) if c.attnum == 4));
    Ok(())
}

#[test]
fn self_join_omits_synthesized_is_not_null_for_not_null_column_only_when_not_nullable() -> Result<()> {
    use pgarbor_catalog::ddl::spec::{ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateTableSpec};
    use pgarbor_catalog::model::relation::Persistence;
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::BoundStatement;
    use pgarbor_types::{IoConfig, TypeId};

    let (mut kv, env) = testing::bootstrapped()?;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let mut y = ColumnSpec::new("y", TypeId::INT4);
        y.not_null = Some(None);
        t.create_table(&CreateTableSpec {
            namespace: 2200,
            name: "tbl_phv".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("x", TypeId::INT4), y],
            constraints: vec![ConstraintSpec::new(ConstraintSpecKind::PrimaryKey {
                columns: vec!["y".into()],
                include: Vec::new(),
            })],
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        })?;
        Ok(())
    })?;

    let run = |sql: &str| -> Result<BoundSelect> {
        let raw = pgarbor_sql::parse_one(sql)?;
        let bctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".into() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let BoundStatement::Query(q) = pgarbor_sql::bind(&raw, &bctx)?.statement else {
            return Err(pgarbor_common::PgError::internal("expected query"));
        };
        let sel = q.as_select().ok_or_else(|| pgarbor_common::PgError::internal("expected select"))?;
        let pctx = crate::context::PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: crate::context::PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&pctx);
        let mut pulled = Vec::new();
        Ok(remove_self_joins(&mut st, sel, &mut pulled, &q.locking)?.expect("self join removed"))
    };

    let rewritten = run("SELECT 1 FROM tbl_phv t1 JOIN tbl_phv tl JOIN tbl_phv tr ON tr.y = tl.y ON true WHERE tl.x = t1.x % 2")?;
    let FromItem::Join(top) = &rewritten.from[0] else { panic!("expected join") };
    assert!(
        matches!(top.quals.as_ref().map(|q| &q.kind), None | Some(ExprKind::Const(pgarbor_types::Datum::Bool(true)))),
        "expected NOT NULL column join qual to be omitted, got {:?}",
        top.quals
    );

    // User-written `IS NOT NULL` is preserved.
    let explicit = run("SELECT 1 FROM tbl_phv tl JOIN tbl_phv tr ON tr.y = tl.y WHERE tr.y IS NOT NULL")?;
    assert!(explicit.where_.is_some(), "explicit IS NOT NULL must be kept");
    Ok(())
}
