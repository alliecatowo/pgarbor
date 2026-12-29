// These tests bind whole statements, so they need the statement binder (SQL-04) and the query
// binder (SQL-16) and run centrally once those are in place.
use super::*;
use crate::binder::context::{BindContext, BindOutput, BindSession};
use crate::binder::dispatch::bind_statement;
use crate::ir::{QueryBody, RangeKind, SetOpKind};
use pgarbor_catalog::CatalogEnv;
use pgarbor_types::context::IoConfig;

fn bind_sql(env: &CatalogEnv, sql: &str) -> Result<BindOutput> {
    let stmt = crate::parser::parse_one(sql)?;
    let ctx = BindContext {
        env,
        session: BindSession { database: String::from("pgarbor") },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    bind_statement(&stmt, &ctx)
}

fn query_of(out: &BindOutput) -> Option<&crate::ir::BoundQuery> {
    match &out.statement {
        crate::ir::BoundStatement::Query(q) => Some(q.as_ref()),
        _ => None,
    }
}

#[test]
fn simple_cte_is_visible_to_main_query() {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let out = bind_sql(&env, "with x as (select 1 a) select * from x").expect("bind");
    let q = query_of(&out).expect("query");
    assert_eq!(q.ctes.len(), 1);
    assert_eq!(q.ctes[0].columns.len(), 1);
    assert_eq!(q.ctes[0].columns[0].name, "a");
    assert_eq!(q.ctes[0].columns[0].ty.oid, pgarbor_types::oids::INT4);
    assert!(!q.ctes[0].recursive);
    // Set by the caller from the frame before `pop_with` (see the `pop_with` docs).
    assert_eq!(q.ctes[0].ref_count, 1);
}

#[test]
fn duplicate_name_is_42712() {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let err = bind_sql(&env, "with x as (select 1), x as (select 2) select 1").expect_err("dup");
    assert_eq!(err.sqlstate, SqlState::DUPLICATE_ALIAS);
    assert_eq!(err.message, "WITH query name \"x\" specified more than once");
}

#[test]
fn recursive_cte_has_union_body() {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let out = bind_sql(
        &env,
        "with recursive r(n) as (select 1 union all select n+1 from r where n < 5) select * from r",
    )
    .expect("bind");
    let q = query_of(&out).expect("query");
    assert!(q.ctes[0].recursive);
    match &q.ctes[0].body {
        CteBody::Query(bq) => match &bq.body {
            QueryBody::SetOp(s) => {
                assert_eq!(s.op, SetOpKind::Union);
                assert!(s.all);
            }
            other => panic!("expected SetOp body, got {other:?}"),
        },
        other => panic!("expected query body, got {other:?}"),
    }
}

#[test]
fn self_reference_in_non_recursive_term_is_42p19() {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let err = bind_sql(
        &env,
        "with recursive r as (select * from r union all select 1) select * from r",
    )
    .expect_err("42P19");
    assert_eq!(err.sqlstate, SqlState::INVALID_RECURSION);
    assert_eq!(
        err.message,
        "recursive reference to query \"r\" must not appear within its non-recursive term"
    );
}

#[test]
fn recursive_with_only_rejects_self_referencing_modifications() {
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
    use pgarbor_catalog::model::{Persistence, RelKind};
    use pgarbor_catalog::testing;
    use pgarbor_types::TypeId;

    let (mut kv, env) = testing::bootstrapped().expect("bootstrap");
    let spec = CreateTableSpec {
        namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE,
        name: "t".into(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("x", TypeId::INT4)],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let (_, env) = testing::run(&mut kv, &env, |txn| {
        txn.create_table(&spec)?;
        Ok(())
    }).expect("create table");

    for sql in [
        "WITH RECURSIVE d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
        "WITH RECURSIVE t AS (DELETE FROM public.t RETURNING *) SELECT * FROM t",
        "WITH RECURSIVE d AS (INSERT INTO t SELECT n FROM r RETURNING x), \
         r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT * FROM d",
    ] {
        let out = bind_sql(&env, sql).expect(sql);
        let q = query_of(&out).expect("query");
        // The items come back as PostgreSQL sorts them, each after those it reads.
        let modify = q.ctes.iter().find(|c| matches!(c.body, CteBody::Modify(_))).expect("the writing item");
        assert!(!modify.recursive);
    }

    let sql = "WITH RECURSIVE d(n) AS (INSERT INTO t SELECT n FROM d RETURNING x) SELECT 1";
    let err = bind_sql(&env, sql).expect_err("recursive DML is invalid");
    assert_eq!(err.sqlstate, SqlState::INVALID_RECURSION);
    assert_eq!(err.message, "recursive query \"d\" must not contain data-modifying statements");
    assert_eq!(err.position, Some(16));
    let err = bind_sql(&env, "WITH RECURSIVE d AS (DELETE FROM d RETURNING *) SELECT 1")
        .expect_err("the modifying target names the CTE");
    assert_eq!(err.sqlstate, SqlState::INVALID_RECURSION);
    assert_eq!(err.position, Some(16));
}

#[test]
fn column_alias_count_mismatch_is_42p10() {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let err = bind_sql(&env, "with x(a, b) as (select 1) select * from x").expect_err("42P10");
    assert_eq!(err.sqlstate, SqlState::INVALID_COLUMN_REFERENCE);
    assert_eq!(err.message, "WITH query \"x\" has 1 columns available but 2 columns specified");
}

#[test]
fn data_modifying_cte_binds_as_modify() {
    let (env, _) = pgarbor_catalog::testing::with_tables(&[("t", &[("a", 23)])]).expect("table t");
    let out = bind_sql(&env, "with d as (delete from t returning *) select * from d").expect("bind");
    let q = query_of(&out).expect("query");
    assert!(matches!(q.ctes[0].body, CteBody::Modify(_)));
}

#[test]
fn nested_data_modifying_cte_is_0a000() {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let err = bind_sql(&env, "select * from (with d as (delete from t returning *) select * from d) s")
        .expect_err("0A000");
    assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
}

#[test]
fn with_items_follow_the_items_they_read() {
    assert_eq!(dependency_order(3, &[]), Ok(vec![0, 1, 2]));
    // Item 1 is the first that can lead, and trades places with item 0; then 2 does.
    assert_eq!(dependency_order(3, &[(0, 2)]), Ok(vec![1, 2, 0]));
    assert_eq!(dependency_order(2, &[(0, 1), (1, 0)]), Err(0));
}

#[test]
fn a_reference_is_judged_where_it_is_written() {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let error = |body: &str| {
        let sql = format!("WITH RECURSIVE x(n) AS ({body}) SELECT * FROM x");
        bind_sql(&env, &sql).expect_err("42P19").into_inner().message
    };
    let within = |place: &str| format!("recursive reference to query \"x\" must not appear within {place}");
    assert_eq!(error("SELECT n FROM x UNION ALL SELECT 1"), within("its non-recursive term"));
    assert_eq!(error("SELECT 1 UNION ALL SELECT n FROM x WHERE n IN (SELECT n FROM x)"), within("a subquery"));
    assert_eq!(error("SELECT 1 UNION ALL SELECT (SELECT n FROM x) FROM x"), within("a subquery"));
    assert_eq!(error("WITH y AS (SELECT * FROM x) SELECT 1 UNION SELECT * FROM y"), within("a subquery"));
    assert_eq!(error("SELECT 1 UNION ALL (SELECT 2 EXCEPT SELECT n FROM x)"), within("EXCEPT"));
    assert!(bind_sql(&env, "WITH RECURSIVE x(n) AS (SELECT 1 UNION ALL (WITH y AS (SELECT * FROM x) SELECT * FROM y)) SELECT * FROM x").is_ok());
}

#[test]
fn range_kind_variant_is_matchable() {
    let k = RangeKind::Cte { cte_index: 0, levels_up: 0, recursive_self: true, collations: Vec::new(), frame: 0 };
    assert!(matches!(k, RangeKind::Cte { recursive_self: true, .. }));
}
