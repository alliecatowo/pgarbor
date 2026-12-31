use super::*;

#[test]
fn a_hash_class_with_an_equality_of_its_own_hashes_with_its_function() {
    let (_db, mut s) = crate::support::open_main();
    execute(
        &mut s,
        "CREATE EXTENSION citext;
         CREATE TABLE c(k citext);
         CREATE FUNCTION same_length(citext, citext) RETURNS bool LANGUAGE sql IMMUTABLE
             AS 'SELECT length($1::text) = length($2::text)';
         CREATE FUNCTION hash_length(citext) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT length($1::text)';
         CREATE OPERATOR === (LEFTARG = citext, RIGHTARG = citext, FUNCTION = same_length, HASHES);
         CREATE OPERATOR CLASS by_length FOR TYPE citext USING hash
             AS OPERATOR 1 ===, FUNCTION 1 hash_length(citext);
         CREATE OPERATOR CLASS as_citext FOR TYPE citext USING hash
             AS OPERATOR 1 =, FUNCTION 1 citext_hash(citext)",
    );
    execute(&mut s, "INSERT INTO c VALUES ('ab'), ('CD'), ('xyz')");
    execute(&mut s, "CREATE INDEX c_length ON c USING hash (k by_length)");
    execute(&mut s, "SET enable_seqscan = off");
    let found = rows(&mut s, "SELECT k::text FROM c WHERE k === 'zz' ORDER BY 1");
    assert_eq!(found, [[Datum::text("CD")], [Datum::text("ab")]]);
    execute(&mut s, "CREATE INDEX ON c USING hash (k as_citext)");
}

#[test]
fn a_recursive_seed_takes_the_collation_of_an_outer_column() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, SETUP);
    execute(&mut s, "CREATE TABLE o(a text COLLATE ci); CREATE TABLE p(b text COLLATE ui); INSERT INTO o VALUES ('a')");
    // The recursive term compares under the collation of the seed, from whichever level it reads.
    for source in ["c", "(SELECT * FROM c) u"] {
        let sql = format!(
            "WITH RECURSIVE c(v, n) AS (SELECT a, 1 FROM o UNION ALL SELECT v, n + 1 FROM {source} WHERE v = 'A' AND n < 3)
             SELECT count(*)::text FROM c"
        );
        assert_eq!(lines(&mut s, &sql), ["3"], "{sql}");
    }
    // The work table has the outer column's collation, which conflicts with the other one. The second
    // query reads it through a WITH list of the recursive query itself.
    let arm = "SELECT x, n + 1 FROM (SELECT v AS x, n FROM c WHERE n < 3 UNION SELECT b, 3 FROM p) u";
    for sql in [
        format!("SELECT (WITH RECURSIVE c(v, n) AS (SELECT o.a, 1 UNION ALL {arm}) SELECT count(*) FROM c) FROM o"),
        format!("WITH RECURSIVE c(v, n) AS (WITH w AS (SELECT a FROM o) SELECT a, 1 FROM w UNION ALL {arm}) SELECT 1"),
    ] {
        let refused = s.simple_query(&sql);
        assert!(refused.is_err_and(|e| e.sqlstate.code() == "42P21"), "{sql}");
    }
    let sql = "SELECT (WITH w(v) AS (SELECT o.a) SELECT COLLATION FOR (v) FROM w) FROM o";
    assert_eq!(lines(&mut s, sql), ["ci"]);
}

#[test]
fn a_function_scan_keeps_the_declared_collations_of_a_row_type() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, SETUP);
    execute(
        &mut s,
        "CREATE TABLE r(n int, v text COLLATE ci); CREATE TABLE r1(v text COLLATE ci);
         CREATE FUNCTION f() RETURNS SETOF r LANGUAGE sql AS 'SELECT 1, ''a''';
         CREATE FUNCTION f1() RETURNS SETOF r1 LANGUAGE sql AS 'SELECT ''a''';
         CREATE FUNCTION g() RETURNS r LANGUAGE sql AS 'SELECT 1, ''a'''",
    );
    for from in ["f()", "f1()", "g() WITH ORDINALITY", "unnest(ARRAY[ROW(1, 'a')::r])"] {
        let sql = format!("SELECT concat_ws('|', COLLATION FOR (v), v = 'A') FROM {from}");
        assert_eq!(lines(&mut s, &sql), ["ci|t"], "{sql}");
    }
}

#[test]
fn composite_values_compare_their_fields_under_the_declared_collations() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, SETUP);
    execute(&mut s, "CREATE TYPE ct AS (x text COLLATE ci); CREATE TYPE outer_ct AS (i ct, a text[])");
    execute(&mut s, "CREATE TABLE u(c ct UNIQUE, o outer_ct UNIQUE); INSERT INTO u VALUES (ROW('a'), ROW(ROW('a'), '{b}'))");
    for sql in ["INSERT INTO u(c) VALUES (ROW('A'))", "INSERT INTO u(o) VALUES (ROW(ROW('A'), '{b}'))"] {
        let refused = s.simple_query(sql);
        assert!(refused.is_err_and(|e| e.sqlstate.code() == "23505"), "{sql}");
    }
    let sql = "SELECT concat_ws('|', ROW('a')::ct = ROW('A')::ct, ROW('a')::ct < ROW('B')::ct,
        (SELECT count(*) FROM u WHERE c = ROW('A')::ct),
        (SELECT count(DISTINCT v) FROM (VALUES (ROW('a')::ct), (ROW('A')::ct)) t(v)))";
    assert_eq!(lines(&mut s, sql), ["t|t|1|1"]);
}

#[test]
fn an_expression_key_takes_the_collation_of_its_expression() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, SETUP);
    execute(
        &mut s,
        "CREATE COLLATION ai (provider = icu, locale = 'und-u-ks-level1', deterministic = false);
         CREATE TABLE e(s text COLLATE ci, r text COLLATE ai);
         CREATE UNIQUE INDEX e_concat ON e((s || ''));
         CREATE INDEX e_explicit ON e((s || r) COLLATE ai);
         CREATE INDEX e_paren ON e((s));
         INSERT INTO e VALUES ('a', 'x')",
    );
    let taken = s.simple_query("INSERT INTO e VALUES ('A', 'y')");
    assert!(taken.is_err_and(|e| e.sqlstate.code() == "23505"));
    let undecided = s.simple_query("CREATE INDEX ON e((s || r))");
    assert!(undecided.is_err_and(|e| e.sqlstate.code() == "42P22"));
    let collations = "SELECT string_agg(c.collname, ',' ORDER BY i.indexrelid::regclass::text)
                        FROM pg_index i JOIN pg_collation c ON c.oid = i.indcollation[0]
                       WHERE i.indrelid = 'e'::regclass";
    assert_eq!(lines(&mut s, collations), ["ci,ai,ci"]);
    let definitions = "SELECT substring(pg_get_indexdef(indexrelid) from 'USING btree (.*)$')
                         FROM pg_index WHERE indrelid = 'e'::regclass ORDER BY indexrelid::regclass::text";
    assert_eq!(lines(&mut s, definitions), ["(((s || ''::text)))", "(((s || r)) COLLATE ai)", "(s)"]);
    // The expression key follows its column to another collation.
    execute(&mut s, "DROP INDEX e_explicit; ALTER TABLE e ALTER s TYPE text COLLATE ai");
    assert_eq!(lines(&mut s, collations), ["ai,ai"]);
    assert_eq!(lines(&mut s, definitions), ["(((s || ''::text)))", "(s)"]);
    let taken = s.simple_query("INSERT INTO e VALUES ('á', 'y')");
    assert!(taken.is_err_and(|e| e.sqlstate.code() == "23505"));
    execute(&mut s, "ALTER TABLE e ALTER s TYPE text COLLATE \"C\"; INSERT INTO e VALUES ('A', 'y')");
}

#[test]
fn a_join_operand_keeps_its_own_collation_under_that_of_the_join() {
    let (_db, mut s) = crate::support::open_main();
    execute(
        &mut s,
        "CREATE TABLE a(x text COLLATE \"C\"); CREATE TABLE b(y text COLLATE \"C\");
         INSERT INTO a VALUES ('a'); INSERT INTO b VALUES ('a'), ('Z')",
    );
    let sql = "SELECT y FROM a JOIN b ON GREATEST(a.x, 'Z') = b.y COLLATE \"en-x-icu\"";
    for method in ["hashjoin", "mergejoin", "nestloop"] {
        execute(&mut s, &format!("SET enable_hashjoin = {}; SET enable_mergejoin = {}; SET enable_nestloop = {}",
            method == "hashjoin", method == "mergejoin", method == "nestloop"));
        assert_eq!(lines(&mut s, sql), ["a"], "{method}");
    }
}

#[test]
fn another_collation_evaluates_index_expressions_and_predicates_again() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, SETUP);
    for index in ["((a = 'x'))", "(b) WHERE a = 'x'"] {
        execute(
            &mut s,
            &format!(
                "CREATE TABLE r(a text COLLATE \"C\", b int); CREATE UNIQUE INDEX ON r {index};
                 INSERT INTO r VALUES ('x', 1), ('X', 1)"
            ),
        );
        let altered = s.simple_query("ALTER TABLE r ALTER a TYPE text COLLATE ci");
        assert!(altered.is_err_and(|e| e.sqlstate.code() == "23505"), "{index}");
        execute(&mut s, "DROP TABLE r");
    }
}

#[test]
fn an_expression_key_derives_its_collation_from_the_rebound_expression() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, SETUP);
    execute(
        &mut s,
        "CREATE TABLE e(a text COLLATE ui, b text COLLATE ui);
         CREATE UNIQUE INDEX e_case ON e((CASE WHEN a IS NULL THEN b ELSE NULL END));
         CREATE INDEX e_concat ON e((a || ''));
         INSERT INTO e VALUES (NULL, 'x'), (NULL, 'X');
         ALTER TABLE e ALTER a TYPE text COLLATE ci",
    );
    let collations = "SELECT string_agg(c.collname, ',' ORDER BY i.indexrelid::regclass::text)
                        FROM pg_index i JOIN pg_collation c ON c.oid = i.indcollation[0]
                       WHERE i.indrelid = 'e'::regclass";
    assert_eq!(lines(&mut s, collations), ["ui,ci"]);
    // Two implicit collations in one key leave none to order it by.
    execute(&mut s, "ALTER TABLE e ALTER a TYPE text COLLATE ui; CREATE INDEX ON e((b || a))");
    let undecided = s.simple_query("ALTER TABLE e ALTER a TYPE text COLLATE ci");
    assert!(undecided.is_err_and(|e| e.sqlstate.code() == "42P22"));
}

#[test]
fn pattern_ops_refuse_nondeterministic_collations() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, SETUP);
    execute(&mut s, "CREATE TABLE t(a text COLLATE ci, b varchar COLLATE ci, c char(3) COLLATE ci, d text)");
    execute(&mut s, "CREATE INDEX t_d ON t(d text_pattern_ops); CREATE INDEX t_c ON t(a COLLATE \"C\" text_pattern_ops)");
    for (sql, opclass) in [
        ("CREATE UNIQUE INDEX ON t(a text_pattern_ops)", "text_pattern_ops"),
        ("CREATE INDEX ON t(b varchar_pattern_ops)", "varchar_pattern_ops"),
        ("CREATE INDEX ON t(c bpchar_pattern_ops)", "bpchar_pattern_ops"),
        ("CREATE INDEX ON t((a || 'x') text_pattern_ops)", "text_pattern_ops"),
        ("CREATE INDEX ON t(d COLLATE ci text_pattern_ops)", "text_pattern_ops"),
        ("ALTER TABLE t ALTER d TYPE text COLLATE ci", "text_pattern_ops"),
    ] {
        let e = s.simple_query(sql).unwrap_err();
        let message = format!("nondeterministic collations are not supported for operator class \"{opclass}\"");
        assert_eq!((e.sqlstate.code(), e.message.as_str()), ("0A000", message.as_str()), "{sql}");
    }
}

#[test]
fn a_hypothetical_set_aggregate_leaves_its_operands_as_they_evaluate() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE COLLATION en (provider = icu, locale = 'en'); CREATE TABLE u(v text); INSERT INTO u VALUES ('m')");
    // In code point order greatest('a', 'Z') is 'a' and greatest(v, 'Z') is 'm'.
    for (sql, rank) in [
        ("SELECT rank(greatest('a', 'Z')) WITHIN GROUP (ORDER BY v COLLATE en) FROM u", 1),
        ("SELECT rank(greatest('a', 'Z') COLLATE en) WITHIN GROUP (ORDER BY greatest(v, 'Z')) FROM u", 1),
        ("SELECT rank('a' COLLATE en) WITHIN GROUP (ORDER BY v) FROM u", 1),
        ("SELECT rank('Z' COLLATE \"default\") WITHIN GROUP (ORDER BY v) FROM (SELECT v COLLATE en AS v FROM u) x", 1),
        ("SELECT rank('Z') WITHIN GROUP (ORDER BY v) FROM (SELECT v COLLATE en AS v FROM u) x", 2),
    ] {
        assert_eq!(rows(&mut s, sql), vec![vec![Datum::Int8(rank)]], "{sql}");
    }
}

#[test]
fn a_recursive_seed_keeps_the_collation_of_pg_collation_for() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, SETUP);
    execute(&mut s, "CREATE TABLE r(v text COLLATE ci); INSERT INTO r VALUES ('a')");
    let sql = "WITH RECURSIVE t(v) AS (SELECT v FROM r WHERE pg_collation_for(v) = 'CI' UNION ALL SELECT v FROM t WHERE false)
               SELECT v FROM t";
    assert_eq!(lines(&mut s, sql), ["a"]);
}

#[test]
fn an_undecided_expression_key_keeps_its_collate_clause() {
    let (_db, mut s) = crate::support::open_main();
    // The clause is written when the index is made over the conflict, and when a column is altered into it.
    for sql in [
        "CREATE TABLE d(a text COLLATE \"C\", b text COLLATE \"POSIX\", c text COLLATE \"C\")",
        "CREATE INDEX d_made ON d(((a || b) COLLATE \"default\"))",
        "CREATE INDEX d_altered ON d(((a || c) COLLATE \"default\"))",
        "ALTER TABLE d ALTER c TYPE text COLLATE \"POSIX\"",
    ] {
        execute(&mut s, sql);
    }
    for (index, key) in [("d_made", "a || b"), ("d_altered", "a || c")] {
        let definition = format!("CREATE INDEX {index} ON public.d USING btree ((({key})) COLLATE \"default\")");
        assert_eq!(lines(&mut s, &format!("SELECT pg_get_indexdef('{index}'::regclass)")), [definition]);
    }
    // A key over "C" columns derives "C" rather than the collation of its type.
    execute(&mut s, "CREATE INDEX d_c ON d((a || a))");
    let collation = "SELECT c.collname::text FROM pg_index i JOIN pg_collation c ON c.oid = i.indcollation[0]
                      WHERE i.indexrelid = 'd_c'::regclass";
    assert_eq!(lines(&mut s, collation), ["C"]);
    // Once the columns agree on the written collation again, the clause is redundant.
    execute(&mut s, "ALTER TABLE d ALTER a TYPE text, ALTER c TYPE text");
    let altered = "CREATE INDEX d_altered ON public.d USING btree (((a || c)))";
    assert_eq!(lines(&mut s, "SELECT pg_get_indexdef('d_altered'::regclass)"), [altered]);
}

/// The result of a sub-select keeps its collation inside an aggregate argument.
#[test]
fn a_sub_select_in_an_aggregate_argument_compares_under_its_collation() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, SETUP);
    for argument in ["(SELECT q.k COLLATE ci)", "CASE WHEN true THEN (SELECT q.k COLLATE ci) END"] {
        let sql = format!("SELECT count(DISTINCT {argument}) FROM q");
        assert_eq!(rows(&mut s, &sql), vec![vec![Datum::Int8(3)]], "{argument}");
    }
}

#[test]
fn each_pair_of_a_hypothetical_set_aggregate_has_its_own_collation() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, SETUP);
    execute(&mut s, "CREATE COLLATION en (provider = icu, locale = 'en'); CREATE TABLE u(x text, y text)");
    execute(&mut s, "INSERT INTO u VALUES ('a', 'a'), ('a', 'Z'), ('A', 'b'), ('m', 'm')");
    for (call, result) in [
        ("rank('a', 'b') WITHIN GROUP (ORDER BY x COLLATE \"C\", y COLLATE \"POSIX\")", "4"),
        ("rank('a' COLLATE \"C\", 'b') WITHIN GROUP (ORDER BY x, y COLLATE \"POSIX\")", "4"),
        ("rank('a', 'b') WITHIN GROUP (ORDER BY x COLLATE \"C\", y COLLATE en)", "3"),
        ("rank('a', 'a') WITHIN GROUP (ORDER BY x COLLATE ci, y COLLATE \"C\")", "2"),
        ("rank('b', 'a') WITHIN GROUP (ORDER BY y COLLATE \"C\", x COLLATE ci)", "3"),
        ("dense_rank('b', 'a') WITHIN GROUP (ORDER BY x COLLATE en, y COLLATE \"C\")", "4"),
        ("cume_dist('a', 'Z') WITHIN GROUP (ORDER BY x COLLATE ci, y COLLATE en)", "0.8"),
        ("rank('m', 'a') WITHIN GROUP (ORDER BY x COLLATE \"C\", y COLLATE ci)", "4"),
        ("dense_rank('z', 'z') WITHIN GROUP (ORDER BY x COLLATE ci, y COLLATE \"C\")", "5"),
    ] {
        assert_eq!(lines(&mut s, &format!("SELECT ({call})::text FROM u")), [result], "{call}");
    }
    let e = s.simple_query("SELECT rank('a' COLLATE \"C\") WITHIN GROUP (ORDER BY x COLLATE \"POSIX\") FROM u").unwrap_err();
    assert_eq!(e.sqlstate.code(), "42P21", "{}", e.message);
}

#[test]
fn position_under_custom_rules_searches_without_trying_every_substring() {
    let (_db, mut s) = crate::support::open_main();
    for (name, rules) in [("tl", "&b < c"), ("tl2", "&a << x <<< X &d = ch &f < abc")] {
        execute(&mut s, &format!("CREATE COLLATION {name} (provider = icu, locale = 'und', rules = '{rules}', deterministic = false)"));
    }
    for (call, result) in [
        ("position('z' in (repeat('a', 10000) COLLATE tl))", "0"),
        ("position('c' in ('abcabc' COLLATE tl))", "3"),
        ("position('d' in ('aachxd' COLLATE tl2))", "3"),
        ("position('abc' in ('ababcx' COLLATE tl2))", "3"),
        ("position('a' in (U&'bb\\00ADa' COLLATE tl2))", "3"),
        ("position(U&'d\\00AD' in ('zzch\\00AD\\00ADq' COLLATE tl2))", "3"),
        ("replace('xchdchx' COLLATE tl2, 'd', '-')", "x---x"),
        ("split_part('1ch2d3' COLLATE tl2, 'd', 3)", "3"),
    ] {
        assert_eq!(lines(&mut s, &format!("SELECT ({call})::text")), [result], "{call}");
    }
}

/// Results from PostgreSQL 18.6.
#[test]
fn an_ignorable_needle_matches_characters_and_never_the_empty_string() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE COLLATION n (provider = icu, locale = 'und', deterministic = false)");
    execute(&mut s, "CREATE COLLATION r (provider = icu, locale = 'und', deterministic = false, rules = '&b < c')");
    for c in ["n", "r"] {
        let sql = format!(
            "SELECT concat_ws('|', position(U&'\\00AD' IN ('a' COLLATE {c})), position(U&'\\00AD' IN ('' COLLATE {c})), \
             position(U&'\\00AD' IN (U&'\\00ADa' COLLATE {c})), strpos(U&'a\\00AD\\00ADb' COLLATE {c}, U&'\\00AD'), \
             replace('ab' COLLATE {c}, U&'\\00AD', 'X'), replace(U&'a\\00ADb' COLLATE {c}, U&'\\00AD', 'X'), \
             split_part(U&'a\\00ADb' COLLATE {c}, U&'\\00AD', 2), \
             array_length(string_to_array(U&'a\\00ADb' COLLATE {c}, U&'\\00AD'), 1))"
        );
        assert_eq!(lines(&mut s, &sql), ["0|0|1|2|ab|aXb|b|2"], "{c}");
    }
}
