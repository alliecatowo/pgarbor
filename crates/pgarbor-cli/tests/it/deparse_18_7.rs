//! Deparsed text that PostgreSQL 18.7 prints (the values below are from the 18.7 server): the operand
//! of IN / ANY / ALL keeps its parentheses under pretty parens, and an UPDATE, DELETE or MERGE target
//! alias always has AS before it.
use serde_json::json;
use support::*;

use crate::support;

#[test]
fn in_and_all_operands_keep_their_parentheses() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE TABLE t (x int, y int, b bool)"));
    json_ok(c.sql(
        "main",
        "CREATE VIEW v AS SELECT (x > 0 OR y > 0) IN (SELECT false) AS c12, (x < y) <> ALL (SELECT false) AS c, \
         (NOT x > 0) IN (SELECT false) AS n, ((x > 0) AND (y > 0)) = ANY (SELECT false) AS a FROM t",
    ));
    assert_eq!(
        c.rows("main", "SELECT pg_get_viewdef('v', true)"),
        json!([[concat!(
            " SELECT ((x > 0 OR y > 0) IN ( SELECT false)) AS c12,\n",
            "    ((x < y) <> ALL ( SELECT false)) AS c,\n",
            "    ((NOT x > 0) IN ( SELECT false)) AS n,\n",
            "    ((x > 0 AND y > 0) IN ( SELECT false)) AS a\n",
            "   FROM t;"
        )]])
    );
}

#[test]
fn dml_target_alias_is_written_with_as() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE TABLE t2 (x int, y int)"));
    json_ok(c.sql("main", "CREATE RULE r5 AS ON DELETE TO t2 DO INSTEAD DELETE FROM t2 AS set WHERE set.x = 1"));
    json_ok(c.sql("main", "CREATE RULE r6 AS ON UPDATE TO t2 DO INSTEAD UPDATE t2 AS set SET x = 1"));
    assert_eq!(
        c.rows("main", "SELECT pg_get_ruledef(oid) FROM pg_rewrite WHERE rulename = 'r5'"),
        json!([[
            "CREATE RULE r5 AS\n    ON DELETE TO public.t2 DO INSTEAD  DELETE FROM t2 AS set\n  WHERE (set.x = 1);"
        ]])
    );
    assert_eq!(
        c.rows("main", "SELECT pg_get_ruledef(oid) FROM pg_rewrite WHERE rulename = 'r6'"),
        json!([["CREATE RULE r6 AS\n    ON UPDATE TO public.t2 DO INSTEAD  UPDATE t2 AS set SET x = 1;"]])
    );
}
