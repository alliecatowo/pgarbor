use crate::support;
use pgarbor_types::Datum;
use support::{execute, rows};

#[test]
fn a_function_named_conflict_in_a_join_condition_is_not_a_conflict_target() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE FUNCTION conflict(int) RETURNS bool LANGUAGE sql AS 'SELECT $1 > 0'");
    execute(&mut s, "CREATE TABLE c(id int)");
    execute(&mut s, "CREATE TABLE d(id int PRIMARY KEY)");
    execute(&mut s, "INSERT INTO c VALUES (1), (2)");
    let join = "SELECT x.id FROM c x JOIN c y ON conflict(x.id) AND x.id = y.id";
    assert_eq!(rows(&mut s, &format!("{join} WHERE x.id = 1")), vec![vec![Datum::Int4(1)]]);
    for tail in [
        "",
        " ON CONFLICT (id) DO NOTHING",
        " WHERE x.id > 0 ON CONFLICT ((id)) DO UPDATE SET id = EXCLUDED.id",
    ] {
        execute(&mut s, "DELETE FROM d");
        execute(&mut s, &format!("INSERT INTO d SELECT x.id FROM c x JOIN c y ON conflict(x.id) AND x.id = y.id{tail}"));
    }
    execute(&mut s, "DELETE FROM d");
    execute(&mut s, "INSERT INTO d SELECT x.id FROM c x JOIN c y ON conflict(x.id) WHERE x.id = y.id ON CONFLICT DO NOTHING");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM d"), vec![vec![Datum::Int8(2)]]);
}

#[test]
fn on_conflict_where_matches_pg18_constant_and_null_folding() {
    let (_db, mut s) = crate::support::open_main();
    let no_arbiter = "42P10 there is no unique or exclusion constraint matching the ON CONFLICT specification";

    // Non-partial unique index: PG 18.7 matches even for false / 1 = 2 / a = NULL / NULL.
    execute(&mut s, "CREATE TABLE oc_np (a int UNIQUE, b int)");
    for (i, pred) in [
        "false",
        "true",
        "1 = 2",
        "NULL",
        "a = NULL",
        "b > 0 AND false",
        "b > 0 AND NULL",
    ]
    .into_iter()
    .enumerate()
    {
        let sql = format!("INSERT INTO oc_np VALUES ({i}, 1) ON CONFLICT (a) WHERE {pred} DO NOTHING");
        assert_eq!(support::seen(&mut s, &sql), "", "{sql}");
    }

    // Partial unique index WHERE b > 0.
    execute(&mut s, "CREATE TABLE oc_gt (a int, b int)");
    execute(&mut s, "CREATE UNIQUE INDEX oc_gt_idx ON oc_gt (a) WHERE b > 0");
    for (i, pred) in [
        "b > 0",
        "b = 1",
        "b > 0 OR false",
        "b > 0 OR NULL",
        "b > 0 AND (b = 1 OR 1 = 2)",
        "b = 1 OR a = NULL",
        "(b = 1 AND NULL) OR (b = 2)",
        "b = 1 AND coalesce(NULL::bool, true)",
        "CASE WHEN true THEN b > 0 ELSE false END",
        "CASE WHEN false THEN false ELSE b > 0 END",
        "b = ANY('{}'::int[])",
        "b IN (1, NULL)",
    ]
    .into_iter()
    .enumerate()
    {
        let sql = format!("INSERT INTO oc_gt VALUES ({i}, 1) ON CONFLICT (a) WHERE {pred} DO NOTHING");
        assert_eq!(support::seen(&mut s, &sql), "", "{sql}");
    }
    for pred in [
        "false",
        "true",
        "1 = 2",
        "1 = 1",
        "NULL",
        "NULL::bool",
        "a = NULL",
        "b = NULL",
        "b > 0 AND false",
        "b > 0 AND 1 = 2",
        "b > 0 AND NULL",
        "b > 0 AND a = NULL",
        "b > 0 AND NOT true",
        "NOT true",
        "NOT NULL",
        "coalesce(false, false)",
        "coalesce(NULL::bool, false)",
        "b = 1 AND coalesce(NULL::bool, false)",
        "b > 0 AND (NULL IS NOT NULL)",
        "CASE WHEN false THEN true ELSE false END",
        "CASE WHEN true THEN false ELSE true END",
        "a = NULL OR false",
        "a = NULL OR true",
    ] {
        let sql = format!("INSERT INTO oc_gt VALUES (99, 1) ON CONFLICT (a) WHERE {pred} DO NOTHING");
        assert_eq!(support::seen(&mut s, &sql), no_arbiter, "{sql}");
    }

    // Partial unique index WHERE b IS NOT NULL (PG 18.7: bare NULL / strict NULL comparison proves IS NOT NULL).
    execute(&mut s, "CREATE TABLE oc_nn (a int, b int)");
    execute(&mut s, "CREATE UNIQUE INDEX oc_nn_idx ON oc_nn (a) WHERE b IS NOT NULL");
    for (i, pred) in [
        "NULL",
        "NULL::bool",
        "a = NULL",
        "b = NULL",
        "NOT NULL",
        "NULL AND NULL",
        "NULL OR NULL",
        "a = NULL AND b = NULL",
        "a = NULL OR b = NULL",
        "1 = 1 AND a = NULL",
        "1 = 2 OR NULL",
        "(b IS NOT NULL AND a = NULL) OR b = 1",
    ]
    .into_iter()
    .enumerate()
    {
        let sql = format!("INSERT INTO oc_nn VALUES ({i}, 1) ON CONFLICT (a) WHERE {pred} DO NOTHING");
        assert_eq!(support::seen(&mut s, &sql), "", "{sql}");
    }
    for pred in [
        "false",
        "1 = 2",
        "b IS NOT NULL AND false",
        "b IS NOT NULL AND 1 = 2",
        "b IS NOT NULL AND NULL",
        "b IS NOT NULL AND a = NULL",
        "b = 1 AND a = NULL",
        "b > 0 AND a = NULL",
        "1 = 1 OR NULL",
    ] {
        let sql = format!("INSERT INTO oc_nn VALUES (99, 1) ON CONFLICT (a) WHERE {pred} DO NOTHING");
        assert_eq!(support::seen(&mut s, &sql), no_arbiter, "{sql}");
    }
}
