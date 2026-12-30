//! Extra unit tests for join column alias lists with recursive `SEARCH`/`CYCLE` CTEs (`SQL-01`).

use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
use pgarbor_catalog::model::{Persistence, RelKind};
use pgarbor_catalog::testing;
use pgarbor_common::Result;
use pgarbor_types::context::IoConfig;
use pgarbor_types::TypeId;

use crate::binder::context::{BindContext, BindSession};
use crate::ir::BoundStatement;

fn setup_env() -> Result<pgarbor_catalog::CatalogEnv> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (_, env) = testing::run(&mut kv, &env, |txn| {
        let spec = CreateTableSpec {
            namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE,
            name: "v".into(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("z", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        txn.create_table(&spec)?;
        Ok(())
    })?;
    Ok(env)
}

fn bind_cols(env: &pgarbor_catalog::CatalogEnv, sql: &str) -> Result<Vec<String>> {
    let ctx = BindContext {
        env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let raw = crate::parse_one(sql)?;
    let BoundStatement::Query(q) = crate::bind(&raw, &ctx)?.statement else {
        panic!("expected query for: {sql}");
    };
    Ok(q.output.into_iter().map(|c| c.name).collect())
}

#[test]
fn join_alias_with_search_and_cycle() -> Result<()> {
    let env = setup_env()?;
    let cases = [
        ("SEARCH DEPTH FIRST BY x SET seq SELECT * FROM t", vec!["x", "y", "seq"]),
        ("SEARCH BREADTH FIRST BY x SET seq SELECT * FROM t", vec!["x", "y", "seq"]),
        ("CYCLE x SET is_cycle USING path SELECT * FROM t", vec!["x", "y", "is_cycle", "path"]),
    ];

    for (clause, expected) in cases {
        // Full column aliases on (t JOIN v) AS j(a, b, c)
        let sql = format!(
            "WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT j.a, j.b FROM (t JOIN v ON true) AS j(a, b, c) WHERE false) {clause}"
        );
        assert_eq!(bind_cols(&env, &sql)?, expected, "{sql}");

        // Partial column aliases on (t JOIN v) AS j(a, b)
        let sql = format!(
            "WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT j.a, j.b FROM (t JOIN v ON true) AS j(a, b) WHERE false) {clause}"
        );
        assert_eq!(bind_cols(&env, &sql)?, expected, "{sql}");

        // Reversed join order (v JOIN t) AS j(c, a, b)
        let sql = format!(
            "WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT j.a, j.b FROM (v JOIN t ON true) AS j(c, a, b) WHERE false) {clause}"
        );
        assert_eq!(bind_cols(&env, &sql)?, expected, "{sql}");

        // SELECT j.* excludes hidden SEARCH/CYCLE columns (matches 2 columns when v has 0 cols)
        let sql = format!(
            "WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT j.* FROM (t JOIN (SELECT) AS e ON true) AS j(a, b) WHERE false) {clause}"
        );
        assert_eq!(bind_cols(&env, &sql)?, expected, "{sql}");

        // SELECT * excludes hidden SEARCH/CYCLE columns
        let sql = format!(
            "WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT * FROM (t JOIN (SELECT) AS e ON true) AS j(a, b) WHERE false) {clause}"
        );
        assert_eq!(bind_cols(&env, &sql)?, expected, "{sql}");

        // Too many aliases reports 42P10 counting only non-hidden join columns
        let sql = format!(
            "WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT j.a, j.b FROM (t JOIN v ON true) AS j(a, b, c, d) WHERE false) {clause}"
        );
        let err = bind_cols(&env, &sql).expect_err(&sql);
        assert_eq!(err.sqlstate.code(), "42P10", "{sql}: {err:?}");
        assert_eq!(
            err.message,
            "join expression \"j\" has 3 columns available but 4 columns specified",
            "{sql}"
        );
    }
    Ok(())
}

#[test]
fn join_alias_collision_with_search_column_is_ambiguous() -> Result<()> {
    let env = setup_env()?;
    // Known limitation: PGArbor rewrites SEARCH/CYCLE references by SQL name rather than post-analysis
    // `makeVar` (PG 18.7 `rewriteSearchCycle.c`), so renaming a user column to `seq` leaves the hidden
    // `seq` untouched and raises 42702 ambiguous.
    let sql = "WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT j.seq, j.y FROM (v JOIN t ON true) AS j(c, seq, y) WHERE false) SEARCH DEPTH FIRST BY x SET seq SELECT * FROM t";
    let err = bind_cols(&env, sql).expect_err(sql);
    assert_eq!(err.sqlstate.code(), "42702", "{sql}: {err:?}");
    assert!(err.message.contains("ambiguous"), "{sql}: {err:?}");

    // Renaming a user column to `is_cycle` with CYCLE also leaves hidden `is_cycle` untouched.
    let sql = "WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT j.is_cycle, j.y FROM (v JOIN t ON true) AS j(c, is_cycle, y) WHERE false) CYCLE x SET is_cycle USING path SELECT * FROM t";
    let err = bind_cols(&env, sql).expect_err(sql);
    assert_eq!(err.sqlstate.code(), "42702", "{sql}: {err:?}");
    assert!(err.message.contains("ambiguous"), "{sql}: {err:?}");
    Ok(())
}

#[test]
fn cycle_escape_string_marks_bind_and_bad_mark_returns_42601() -> Result<()> {
    let env = setup_env()?;
    let ok = "WITH RECURSIVE t(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM t WHERE x < 2) CYCLE x SET is_cycle TO E'y' DEFAULT E'n' USING path SELECT * FROM t";
    assert_eq!(bind_cols(&env, ok)?, vec!["x", "is_cycle", "path"]);

    // Escaped backslashes, escaped quotes, and doubled quotes must not be double-decoded.
    for (to_lit, def_lit) in [
        ("E'\\\\'", "E'\\''"),
        ("E'\\\\n'", "E'a\\\\b'"),
        ("'a''b'", "'c''d'"),
    ] {
        let q = format!(
            "WITH RECURSIVE t(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM t WHERE x < 2) \
             CYCLE x SET is_cycle TO {to_lit} DEFAULT {def_lit} USING path SELECT * FROM t"
        );
        assert_eq!(bind_cols(&env, &q)?, vec!["x", "is_cycle", "path"], "{q}");
    }

    let bad = "WITH RECURSIVE t(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM t WHERE x < 2) CYCLE x SET is_cycle TO 'y' + USING path SELECT * FROM t";
    let err = bind_cols(&env, bad).expect_err(bad);
    assert_eq!(err.sqlstate.code(), "42601", "{bad}: {err:?}");
    assert_eq!(err.message, "syntax error at or near \"+\"", "{bad}: {err:?}");
    assert_eq!(err.position, Some(105), "exact position of '+': {err:?}");
    Ok(())
}
