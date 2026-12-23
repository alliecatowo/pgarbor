//! What the catalog says about partitioned tables and indexes. Every expected row was read from
//! PostgreSQL 18.6 over the same statements.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// The one text column of `sql`'s rows; the queries join their columns with `concat_ws`.
fn lines(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .map(|row| match row.as_slice() {
            [Datum::Text(t)] => t.to_string(),
            other => panic!("expected one text column, got {other:?}"),
        })
        .collect()
}

fn setup(statements: &[&str]) -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in statements {
        execute(&mut s, sql);
    }
    (db, s)
}

const TABLES: &[&str] = &[
    "CREATE TABLE r(a int NOT NULL, b text, c numeric) PARTITION BY RANGE (a, b)",
    "CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (1, 'a') TO (10, 'm')",
    "CREATE TABLE rd PARTITION OF r DEFAULT",
    "CREATE TABLE l(a int, b text, PRIMARY KEY (b)) PARTITION BY LIST (b)",
    "CREATE TABLE l1 PARTITION OF l FOR VALUES IN ('x', 'y')",
    "CREATE TABLE l2 PARTITION OF l FOR VALUES IN ('z') PARTITION BY HASH (b)",
    "CREATE TABLE l2a PARTITION OF l2 FOR VALUES WITH (MODULUS 2, REMAINDER 0)",
    "CREATE INDEX r_a ON r(a)",
    "CREATE INDEX r_only ON ONLY r(c)",
];

#[test]
fn pg_class_flags_of_partitioned_tables_and_indexes() {
    let (_db, mut s) = setup(TABLES);
    let got = lines(
        &mut s,
        "SELECT concat_ws('|', relname, relkind, relfilenode = 0, relpages, reltuples, relhasindex, relhassubclass,
                          relispartition, pg_get_expr(relpartbound, oid))
         FROM pg_class WHERE relnamespace = 'public'::regnamespace AND relkind IN ('r', 'p', 'i', 'I') ORDER BY relname",
    );
    assert_eq!(
        got,
        [
            "l|p|t|0|-1|t|t|f",
            "l1|r|f|0|-1|t|f|t|FOR VALUES IN ('x', 'y')",
            "l1_pkey|i|f|1|0|f|f|t",
            "l2|p|t|0|-1|t|t|t|FOR VALUES IN ('z')",
            "l2_pkey|I|t|0|0|f|t|t",
            "l2a|r|f|0|-1|t|f|t|FOR VALUES WITH (modulus 2, remainder 0)",
            "l2a_pkey|i|f|1|0|f|f|t",
            "l_pkey|I|t|0|0|f|t|f",
            "r|p|t|0|-1|t|t|f",
            "r1|r|f|0|-1|t|f|t|FOR VALUES FROM (1, 'a') TO (10, 'm')",
            "r1_a_idx|i|f|1|0|f|f|t",
            "r_a|I|t|0|0|f|t|f",
            "r_only|I|t|0|0|f|f|f",
            "rd|r|f|0|-1|t|f|t|DEFAULT",
            "rd_a_idx|i|f|1|0|f|f|t",
        ]
    );
}

#[test]
fn partition_functions_walk_indexes() {
    let (_db, mut s) = setup(TABLES);
    // No ORDER BY: the function returns a parent's partitions in OID order.
    let tree = "SELECT concat_ws('|', relid::regclass, coalesce(parentrelid::regclass::text, '-'), isleaf, level)
                FROM pg_partition_tree('REL')";
    assert_eq!(lines(&mut s, &tree.replace("REL", "l_pkey")), [
        "l_pkey|-|f|0",
        "l1_pkey|l_pkey|t|1",
        "l2_pkey|l_pkey|f|1",
        "l2a_pkey|l2_pkey|t|2",
    ]);
    assert_eq!(lines(&mut s, &tree.replace("REL", "l2_pkey")), ["l2_pkey|l_pkey|f|0", "l2a_pkey|l2_pkey|t|1"]);
    assert_eq!(lines(&mut s, &tree.replace("REL", "r_only")), ["r_only|-|f|0"]);
    assert_eq!(
        lines(&mut s, "SELECT relid::regclass::text FROM pg_partition_ancestors('l2a_pkey')"),
        ["l2a_pkey", "l2_pkey", "l_pkey"]
    );
    assert_eq!(lines(&mut s, "SELECT pg_partition_root('l2a_pkey')::text"), ["l_pkey"]);
    execute(&mut s, "CREATE TABLE plain(a int PRIMARY KEY)");
    assert!(lines(&mut s, &tree.replace("REL", "plain_pkey")).is_empty());
}

#[test]
fn partition_tree_lists_siblings_by_oid_not_by_bound() {
    let (_db, mut s) = setup(&[
        "CREATE TABLE p(a int) PARTITION BY RANGE (a)",
        "CREATE TABLE p_high PARTITION OF p FOR VALUES FROM (10) TO (20)",
        "CREATE TABLE p_low PARTITION OF p FOR VALUES FROM (0) TO (10)",
    ]);
    assert_eq!(
        lines(&mut s, "SELECT relid::regclass::text FROM pg_partition_tree('p')"),
        ["p", "p_high", "p_low"]
    );
}

#[test]
fn partition_key_collations_and_operator_classes() {
    let (_db, mut s) = setup(&[
        "CREATE TABLE c1(a varchar(10), b text COLLATE \"POSIX\", c text)
         PARTITION BY RANGE (b COLLATE \"C\", c text_pattern_ops, a, (a || c) COLLATE \"C\")",
        "CREATE TABLE c2(b text) PARTITION BY LIST ((b COLLATE \"C\"))",
        "CREATE TABLE c2a PARTITION OF c2 FOR VALUES IN ('q', 'r')",
        "CREATE TABLE c3(b char(4), i inet, n cidr) PARTITION BY RANGE (b bpchar_pattern_ops, i, n)",
        "CREATE TABLE c3a PARTITION OF c3 FOR VALUES FROM ('q', '1.1.1.1', '1.1.1.1') TO ('r', '1.1.1.1', MAXVALUE)",
        "CREATE TABLE c4(b varchar) PARTITION BY HASH (b varchar_pattern_ops)",
        "CREATE TABLE c5(b varchar) PARTITION BY LIST (b COLLATE \"C\" varchar_ops)",
        "CREATE TABLE c5a PARTITION OF c5 FOR VALUES IN ('1')",
        "CREATE DOMAIN di AS int",
        "CREATE TABLE c6(a di) PARTITION BY RANGE (a)",
        "CREATE TABLE c6a PARTITION OF c6 FOR VALUES FROM (1) TO (5)",
        "CREATE TABLE c7(b text COLLATE \"POSIX\") PARTITION BY LIST (b)",
        "CREATE TABLE c7a PARTITION OF c7 FOR VALUES IN ('x')",
    ]);
    assert_eq!(
        lines(
            &mut s,
            "SELECT concat_ws('|', partrelid::regclass, partstrat, partnatts, partattrs, partclass, partcollation,
                              pg_get_partkeydef(partrelid))
             FROM pg_partitioned_table ORDER BY partrelid::regclass::text"
        ),
        [
            "c1|r|4|2 3 1 0|3126 4217 3126 3126|950 100 100 950|\
             RANGE (b COLLATE \"C\", c text_pattern_ops, a, (((a)::text || c)) COLLATE \"C\")",
            "c2|l|1|1|3126|950|LIST (b COLLATE \"C\")",
            "c3|r|3|1 2 3|4219 10015 10015|100 0 0|RANGE (b bpchar_pattern_ops, i, n)",
            "c4|h|1|1|10057|100|HASH (b varchar_pattern_ops)",
            "c5|l|1|1|10044|950|LIST (b COLLATE \"C\" varchar_ops)",
            "c6|r|1|1|1978|0|RANGE (a)",
            "c7|l|1|1|3126|951|LIST (b)",
        ]
    );
    assert_eq!(
        lines(
            &mut s,
            "SELECT concat_ws('|', relname, pg_get_partition_constraintdef(oid))
             FROM pg_class WHERE relispartition ORDER BY relname"
        ),
        [
            "c2a|((b IS NOT NULL) AND ((b)::text = ANY (ARRAY['q'::text COLLATE \"C\", 'r'::text COLLATE \"C\"])))",
            "c3a|((b IS NOT NULL) AND (i IS NOT NULL) AND (n IS NOT NULL) AND ((b ~>~ 'q   '::character(4)) \
             OR ((b = 'q   '::character(4)) AND (i > '1.1.1.1'::inet)) OR ((b = 'q   '::character(4)) \
             AND (i = '1.1.1.1'::inet) AND ((n)::inet >= '1.1.1.1/32'::cidr))) AND ((b ~<~ 'r   '::character(4)) \
             OR ((b = 'r   '::character(4)) AND (i <= '1.1.1.1'::inet))))",
            "c5a|((b IS NOT NULL) AND ((b)::text = '1'::character varying COLLATE \"C\"))",
            "c6a|((a IS NOT NULL) AND ((a)::integer >= '1'::di) AND ((a)::integer < '5'::di))",
            "c7a|((b IS NOT NULL) AND (b = 'x'::text COLLATE \"POSIX\"))",
        ]
    );
}

#[test]
fn constraint_of_an_operator_class_with_its_own_operators() {
    let mut statements = vec!["CREATE SCHEMA o".to_string()];
    for (name, op, body) in [("lt", "<#", "<"), ("le", "<=#", "<="), ("eq", "=#", "="), ("ge", ">=#", ">="), ("gt", ">#", ">")] {
        statements.push(format!("CREATE FUNCTION o.{name}(int, int) RETURNS bool LANGUAGE sql IMMUTABLE AS 'select $1 {body} $2'"));
        statements.push(format!("CREATE OPERATOR o.{op} (leftarg = int, rightarg = int, function = o.{name})"));
    }
    statements.extend([
        // Only a class without operators of its own is accepted; the family gains them later.
        "CREATE OPERATOR CLASS public.oc FOR TYPE int USING btree AS FUNCTION 1 btint4cmp(int, int)",
        "CREATE TABLE public.r(a int) PARTITION BY RANGE (a public.oc)",
        "CREATE TABLE public.r1 PARTITION OF public.r FOR VALUES FROM (1) TO (10)",
        "CREATE TABLE public.l(a int) PARTITION BY LIST (a public.oc)",
        "CREATE TABLE public.l1 PARTITION OF public.l FOR VALUES IN (1, 2)",
        "ALTER OPERATOR FAMILY public.oc USING btree ADD OPERATOR 1 o.<#(int, int), OPERATOR 2 o.<=#(int, int),
         OPERATOR 3 o.=#(int, int), OPERATOR 4 o.>=#(int, int), OPERATOR 5 o.>#(int, int)",
        "SET search_path = o, public",
    ].map(String::from));
    let (_db, mut s) = setup(&statements.iter().map(String::as_str).collect::<Vec<_>>());
    let definition = |s: &mut Session, table: &str| lines(s, &format!("SELECT pg_get_partition_constraintdef('public.{table}'::regclass)"));
    assert_eq!(definition(&mut s, "r1"), ["((a IS NOT NULL) AND (a >=# 1) AND (a <# 10))"]);
    assert_eq!(definition(&mut s, "l1"), ["((a IS NOT NULL) AND (a =# ANY (ARRAY[1, 2])))"]);
    s.simple_query("SET search_path = public").unwrap();
    assert_eq!(definition(&mut s, "r1"), ["((a IS NOT NULL) AND (a OPERATOR(o.>=#) 1) AND (a OPERATOR(o.<#) 10))"]);
}

#[test]
fn partition_key_collation_and_operator_class_errors() {
    let (_db, mut s) = setup(&[]);
    for (sql, state, message) in [
        (
            "CREATE TABLE x(a int) PARTITION BY RANGE (a COLLATE \"C\")",
            "42804",
            "collations are not supported by type integer",
        ),
        (
            "CREATE TABLE x(b text) PARTITION BY RANGE (b COLLATE \"nope\")",
            "42704",
            "collation \"nope\" for encoding \"UTF8\" does not exist",
        ),
        (
            "CREATE TABLE x(a text COLLATE \"C\", b text COLLATE \"POSIX\") PARTITION BY RANGE ((a || b))",
            "42P16",
            "no collation was derived for partition key column 1 with collatable type text",
        ),
        (
            "CREATE TABLE x(a int) PARTITION BY RANGE (a text_pattern_ops)",
            "42804",
            "operator class \"text_pattern_ops\" does not accept data type integer",
        ),
        (
            "CREATE TABLE x(a text) PARTITION BY RANGE (a nope_ops)",
            "42704",
            "operator class \"nope_ops\" does not exist for access method \"btree\"",
        ),
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!((error.sqlstate.code(), error.message.as_str(), error.position), (state, message, None), "{sql}");
    }
}

#[test]
fn unique_index_must_use_the_partition_key_collation() {
    let (_db, mut s) = setup(&["CREATE TABLE x(a text) PARTITION BY RANGE (a COLLATE \"C\")"]);
    let error = s.simple_query("CREATE UNIQUE INDEX ON x(a)").expect_err("default collation");
    assert_eq!(error.sqlstate.code(), "0A000");
    assert_eq!(error.message, "unique constraint on partitioned table must include all partitioning columns");
    execute(&mut s, "CREATE UNIQUE INDEX ON x(a COLLATE \"C\")");
}

#[test]
fn partitioned_index_and_foreign_key_flags() {
    let (_db, mut s) = setup(&[
        "CREATE TABLE pk(a int PRIMARY KEY)",
        "CREATE TABLE f(a int REFERENCES pk, b int) PARTITION BY LIST (b)",
        "CREATE TABLE f1 PARTITION OF f FOR VALUES IN (1)",
        "CREATE TABLE plain(a int REFERENCES pk)",
        "CREATE INDEX f_only ON ONLY f(a)",
    ]);
    assert_eq!(
        lines(
            &mut s,
            "SELECT concat_ws('|', indisvalid, indisready, indislive) FROM pg_index WHERE indexrelid = 'f_only'::regclass"
        ),
        ["f|t|t"]
    );
    assert_eq!(
        lines(
            &mut s,
            "SELECT concat_ws('|', conname, connoinherit) FROM pg_constraint
             WHERE contype = 'f' AND conparentid = 0 AND conrelid IN ('f'::regclass, 'plain'::regclass) ORDER BY conname"
        ),
        ["f_a_fkey|f", "plain_a_fkey|t"]
    );
}

#[test]
fn a_hash_key_hashes_with_its_operator_class_and_a_multiple_column_update_coerces() {
    let (_db, mut s) = setup(&[
        "CREATE FUNCTION h(value int4, seed int8) RETURNS int8 LANGUAGE sql STRICT IMMUTABLE AS 'SELECT value + seed'",
        "CREATE OPERATOR CLASS ops FOR TYPE int4 USING hash AS OPERATOR 1 =, FUNCTION 2 h(int4, int8)",
        "CREATE TABLE hp(a int) PARTITION BY HASH (a ops)",
        "CREATE TABLE hp0 PARTITION OF hp FOR VALUES WITH (MODULUS 2, REMAINDER 0)",
        "CREATE TABLE hp1 PARTITION OF hp FOR VALUES WITH (MODULUS 2, REMAINDER 1)",
        "INSERT INTO hp SELECT generate_series(1, 4)",
        "CREATE TABLE u(f1 int, f2 name)",
        "INSERT INTO u VALUES (1, 'a')",
        "UPDATE u i SET (f1, f2) = (SELECT i.f1 + 1, i.f2 || '-')",
    ]);
    // The hash of a row is its value plus the seed, combined: the remainders follow the values' parity.
    assert_eq!(
        lines(&mut s, "SELECT concat_ws('|', tableoid::regclass, count(*), count(DISTINCT a % 2)) FROM hp GROUP BY tableoid ORDER BY 1"),
        ["hp0|2|1", "hp1|2|1"]
    );
    assert_eq!(lines(&mut s, "SELECT concat_ws('|', f1, f2) FROM u"), ["2|a-"]);
}
