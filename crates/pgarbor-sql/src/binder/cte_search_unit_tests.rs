use super::*;
use crate::binder::context::{BindContext, BindSession};
use crate::deparse::{ColumnNamer, DeparseCtx, DeparseOptions};
use crate::ir::{BoundStatement, CteBody, QueryBody};
use pgarbor_types::context::IoConfig;
use pgarbor_types::TypeId;

struct DummyNamer;
impl ColumnNamer for DummyNamer {
    fn column(&self, c: &crate::ir::ColumnRef) -> Option<String> {
        Some(format!("r{}_c{}", c.rt_index, c.attnum))
    }
    fn input_ref(&self, i: u32) -> Option<String> {
        Some(format!("in{i}"))
    }
    fn outer_ref(&self, o: &crate::ir::OuterRef) -> Option<String> {
        Some(format!("out{}_{}", o.levels_up, o.index))
    }
    fn subplan(&self, id: u32) -> Option<String> {
        Some(format!("(SubPlan {})", id + 1))
    }
}

#[test]
fn breadth_first_binds_int8inc_depth_field_select() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let raw = crate::parse_one(
        "with recursive test as (select 1 as x union all select x + 1 from test) search breadth first by x set y select * from test limit 5",
    )?;
    let BoundStatement::Query(query) = crate::bind(&raw, &ctx)?.statement else {
        panic!("expected query");
    };
    let CteBody::Query(cte_q) = &query.ctes[0].body else {
        panic!("expected query CTE");
    };
    let QueryBody::SetOp(so) = &cte_q.body else {
        panic!("expected setop");
    };
    let QueryBody::Select(right_sel) = &so.right.body else {
        panic!("expected select");
    };
    let seq_expr = &right_sel.target_list[1].expr;
    let namer = DummyNamer;
    let dctx = DeparseCtx {
        env: &env,
        catalog: &env,
        namer: &namer,
        opts: DeparseOptions { explain: true, ..DeparseOptions::default() },
        io: &ctx.io_config,
    };
    let text = crate::deparse::expr::deparse_expr(&dctx, seq_expr)?;
    assert!(text.contains("int8inc(") && text.contains(".\"*DEPTH*\""), "got: {text}");
    assert!(!text.contains("split_part") && !text.contains("ltrim"), "got: {text}");
    // Verify "*DEPTH*" is NOT exposed to the outer query.
    let bad = crate::parse_one(
        "with recursive test as (select 1 as x union all select x + 1 from test) search breadth first by x set y select (y).\"*DEPTH*\" from test",
    )?;
    assert!(crate::bind(&bad, &ctx).is_err());
    Ok(())
}

#[test]
fn select_star_over_join_with_search_and_cycle() -> Result<()> {
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
    use pgarbor_catalog::model::{Persistence, RelKind};
    use pgarbor_catalog::testing;
    let (mut kv, env) = testing::bootstrapped()?;
    let (_, env) = testing::run(&mut kv, &env, |txn| {
        let mk = |name: &str, cols: Vec<ColumnSpec>| CreateTableSpec {
            namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE,
            name: name.into(), owner: 10, kind: RelKind::Table, persistence: Persistence::Permanent,
            columns: cols, constraints: Vec::new(), options: Vec::new(), if_not_exists: false,
            inherits: Vec::new(), extra: Default::default(),
        };
        txn.create_table(&mk("g0", vec![]))?;
        txn.create_table(&mk("g2", vec![ColumnSpec::new("x", TypeId::INT4), ColumnSpec::new("k", TypeId::INT4)]))?;
        txn.create_table(&mk("gseq", vec![
            ColumnSpec::new("x", TypeId::INT4), ColumnSpec::new("y", TypeId::INT4),
            ColumnSpec::new("seq", TypeId::of(pgarbor_types::oids::INT4_ARRAY)),
        ]))?;
        Ok(())
    })?;
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let bind_cols = |sql: &str| -> Result<Vec<String>> {
        let raw = crate::parse_one(sql)?;
        let BoundStatement::Query(q) = crate::bind(&raw, &ctx)?.statement else { panic!("expected query") };
        Ok(q.output.into_iter().map(|c| c.name).collect())
    };
    let assert_err = |sql: &str, code: &str, needle: &str| {
        let err = bind_cols(sql).expect_err(sql);
        assert_eq!(err.sqlstate.code(), code, "{sql}: {err:?}");
        assert!(err.message.contains(needle), "{sql}: got {:?}", err.message);
    };
    let search = "SEARCH DEPTH FIRST BY x SET seq SELECT * FROM t";
    let cycle = "CYCLE x SET is_cycle USING path SELECT * FROM t";
    for (clause, expected) in [
        (search, vec!["x", "y", "seq"]),
        (cycle, vec!["x", "y", "is_cycle", "path"]),
    ] {
        for body in [
            "SELECT 1, 2 UNION ALL SELECT * FROM t CROSS JOIN g0",
            "SELECT 1, 2 UNION ALL SELECT * FROM (t CROSS JOIN g0) AS j",
            "SELECT 1, 2 UNION ALL SELECT * FROM t AS t2(a, b) CROSS JOIN g0",
            "SELECT 1, 2 UNION ALL SELECT * FROM (SELECT 1 AS x, 2 AS y) s NATURAL JOIN t WHERE false",
        ] {
            assert_eq!(bind_cols(&format!("WITH RECURSIVE t(x, y) AS ({body}) {clause}"))?, expected, "{body} / {clause}");
        }
        for body in [
            "SELECT 1, 10 UNION ALL SELECT * FROM t JOIN g2 USING (x, k) WHERE false",
            "SELECT 1, 10 UNION ALL SELECT * FROM t NATURAL JOIN g2 WHERE false",
        ] {
            let mut exp = expected.clone();
            exp[1] = "k";
            assert_eq!(bind_cols(&format!("WITH RECURSIVE t(x, k) AS ({body}) {clause}"))?, exp, "{body} / {clause}");
        }
        assert_err(&format!("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT * FROM t AS t2(a, b, c) CROSS JOIN g0) {clause}"), "42P10", "table \"t2\" has 2 columns available but 3 columns specified");
        assert_err(&format!("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT * FROM t JOIN g2 ON t.x = g2.x) {clause}"), "42601", "each UNION query must have the same number of columns");
        assert_err(&format!("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT *, 3 FROM t CROSS JOIN g0) {clause}"), "42601", "each UNION query must have the same number of columns");
    }
    // Aliased join preserves explicit j.seq / j.is_cycle lookup while hiding it from *.
    assert_eq!(bind_cols("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT j.x, j.y FROM (t CROSS JOIN g0) AS j WHERE j.seq IS NOT NULL) SEARCH DEPTH FIRST BY x SET seq SELECT * FROM t")?, vec!["x", "y", "seq"]);
    // NATURAL/USING collision semantics match PG 18.7: added columns participate, merged keeps chosen side's hidden flag (if uncoerced).
    assert_eq!(bind_cols("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT * FROM t NATURAL JOIN (SELECT false AS is_cycle, 1 AS x, 2 AS y) s WHERE false) CYCLE x SET is_cycle USING path SELECT * FROM t")?, vec!["x", "y", "is_cycle", "path"]);
    assert_err("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT * FROM (SELECT 1 AS x, 2 AS y, false AS is_cycle) s NATURAL JOIN t WHERE false) CYCLE x SET is_cycle USING path SELECT * FROM t", "42601", "each UNION query must have the same number of columns");
    assert_err("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT * FROM t NATURAL JOIN gseq WHERE false) SEARCH DEPTH FIRST BY x SET seq SELECT * FROM t", "42883", "operator does not exist");
    assert_err("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT x, y FROM t CROSS JOIN (SELECT 1 AS seq) s WHERE seq = 1) SEARCH DEPTH FIRST BY x SET seq SELECT * FROM t", "42702", "ambiguous");
    assert_err("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT * FROM t INNER JOIN (SELECT 1 AS x, 2 AS y, 0::bigint AS is_cycle) s USING (x, y, is_cycle) WHERE false) CYCLE x SET is_cycle TO 1 DEFAULT 0 USING path SELECT * FROM t", "42601", "each UNION query must have the same number of columns");
    assert_eq!(bind_cols("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT * FROM (SELECT 1 AS x, 2 AS y, false AS is_cycle) s RIGHT JOIN t USING (x, y, is_cycle) WHERE false) CYCLE x SET is_cycle USING path SELECT * FROM t")?, vec!["x", "y", "is_cycle", "path"]);
    Ok(())
}
