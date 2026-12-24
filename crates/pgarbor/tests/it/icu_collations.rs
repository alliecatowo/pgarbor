//! ICU collations outside pattern matching: comparisons, aggregates, windows, joins, set operations, indexes
//! and custom rules. Expected values were taken from PostgreSQL 18.6, except where a test says otherwise.

use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

const SETUP: &str = "
    CREATE COLLATION ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false);
    CREATE COLLATION ui (provider = icu, locale = 'und');
    CREATE TABLE q(id int, k text);
    INSERT INTO q VALUES (1, 'b'), (2, 'B'), (3, 'a'), (4, 'A'), (5, 'c'), (6, NULL)";

/// The rows of a query of one text column.
fn lines(s: &mut Session, sql: &str) -> Vec<String> {
    let text = |row: Vec<Datum>| match row.as_slice() {
        [Datum::Text(t)] => t.clone(),
        other => panic!("{sql}: {other:?}"),
    };
    rows(s, sql).into_iter().map(text).collect()
}

#[test]
fn queries_compare_under_the_collation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, SETUP);
    let cases: &[(&str, &[&str])] = &[
        (
            "SELECT concat_ws('|', count(DISTINCT k COLLATE ci), count(DISTINCT k), min(k COLLATE ui), max(k COLLATE ui)) FROM q",
            &["3|5|a|c"],
        ),
        ("SELECT string_agg(k, '' ORDER BY k COLLATE ui) || string_agg(k, '' ORDER BY k COLLATE ui DESC) FROM q", &["aAbBccBbAa"]),
        (
            "SELECT concat_ws('|', id, rank() OVER (ORDER BY k COLLATE ci), count(*) OVER (PARTITION BY k COLLATE ci))
               FROM q WHERE k IS NOT NULL ORDER BY id",
            &["1|3|2", "2|3|2", "3|1|2", "4|1|2", "5|5|1"],
        ),
        ("SELECT concat_ws('|', x.id, y.id) FROM q x JOIN q y ON x.k = y.k COLLATE ci WHERE x.id < y.id ORDER BY 1", &["1|2", "3|4"]),
        ("SELECT id::text FROM q WHERE k COLLATE ci IN (SELECT 'A' UNION ALL SELECT 'C') ORDER BY id", &["3", "4", "5"]),
        ("WITH RECURSIVE r(x) AS (SELECT 'a' COLLATE ci UNION SELECT upper(x) FROM r) SELECT count(*)::text FROM r", &["1"]),
        (
            "SELECT concat_ws('|', 'x' LIKE lower('X' COLLATE ci), 'AbC' = 'abc' COLLATE ci, NULLIF('a' COLLATE ci, 'A') IS NULL, GREATEST('a', 'B' COLLATE ui))",
            &["t|t|t|B"],
        ),
        (
            "SELECT concat_ws('|', 'a' = ANY (ARRAY['A'] COLLATE ci), ARRAY['a'] COLLATE ci = ARRAY['A'],
                array_position(ARRAY['x', 'A'], 'a' COLLATE ci), ROW('a' COLLATE ci, 1) = ROW('A', 1))",
            &["t|t|2|t"],
        ),
    ];
    for (sql, expected) in cases {
        assert_eq!(lines(&mut s, sql), *expected, "{sql}");
    }
}

#[test]
fn indexes_serve_only_their_own_order() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, SETUP);
    let queries: &[(&str, &[&str])] = &[
        ("SELECT id::text FROM q WHERE k COLLATE ui > 'a' AND k COLLATE ui <= 'B' ORDER BY k COLLATE ui", &["4", "1", "2"]),
        ("SELECT id::text FROM q WHERE k > 'a' ORDER BY k COLLATE ui", &["1", "5"]),
        ("SELECT id::text FROM q WHERE k > 'A' AND k < 'b' ORDER BY k", &["2", "3"]),
        ("SELECT id::text FROM q WHERE k = 'a'", &["3"]),
        ("SELECT id::text FROM q WHERE k = 'a' COLLATE ci ORDER BY id", &["3", "4"]),
    ];
    let indexes = [
        "",
        "CREATE INDEX q_i ON q (k)",
        "CREATE INDEX q_i ON q (k COLLATE ui)",
        "CREATE INDEX q_i ON q ((k COLLATE ui) DESC)",
        "CREATE INDEX q_i ON q (k COLLATE ci)",
        "CREATE INDEX q_i ON q USING brin (k)",
    ];
    for index in indexes {
        if !index.is_empty() {
            execute(&mut s, &format!("DROP INDEX IF EXISTS q_i; {index}; SET enable_seqscan = off"));
        }
        for (sql, expected) in queries {
            assert_eq!(lines(&mut s, sql), *expected, "{sql} with {index:?}");
        }
    }
}

#[test]
fn a_new_column_collation_rebuilds_the_index() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, SETUP);
    execute(&mut s, "CREATE TABLE u(k text UNIQUE); INSERT INTO u VALUES ('a'), ('A')");
    let e = s.simple_query("ALTER TABLE u ALTER k TYPE text COLLATE ci").expect_err("duplicate keys");
    assert_eq!(e.sqlstate.code(), "23505");
    assert_eq!(e.message, "could not create unique index \"u_k_key\"");
    assert_eq!(e.detail.as_deref(), Some("Key (k)=(a) is duplicated."));
    execute(&mut s, "ALTER TABLE u ALTER k TYPE text COLLATE ui; DELETE FROM u WHERE k = 'A'; ALTER TABLE u ALTER k TYPE text COLLATE ci");
    execute(&mut s, "INSERT INTO u VALUES ('A') ON CONFLICT (k) DO NOTHING; SET enable_seqscan = off");
    assert_eq!(lines(&mut s, "SELECT k FROM u WHERE k = 'A'"), ["a"]);
}

#[test]
fn collations_of_columns_and_conflicts() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, SETUP);
    execute(&mut s, "CREATE TABLE f(a text COLLATE ci, b text COLLATE ui); INSERT INTO f VALUES ('a', 'a')");
    assert_eq!(lines(&mut s, "SELECT concat_ws('|', COLLATION FOR (b), COLLATION FOR (b || 'x')) FROM f"), ["ui|ui"]);
    let e = s.simple_query("SELECT a < b FROM f").expect_err("conflicting columns");
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42P22", "could not determine which collation to use for string comparison"));
    execute(&mut s, "ALTER TABLE f ALTER a TYPE bool USING a = 'A'");
    assert_eq!(rows(&mut s, "SELECT a FROM f"), vec![vec![Datum::Bool(true)]]);
}

#[test]
fn collation_for_a_subquery() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, SETUP);
    for (argument, wanted) in [
        ("(SELECT 'a' COLLATE ci)", "ci"),
        ("lower((SELECT 'a' COLLATE ci))", "ci"),
        ("ARRAY(SELECT 'a' COLLATE ci)", "ci"),
        ("(SELECT 1::text COLLATE \"C\")", "\"C\""),
        ("(SELECT 'a')", "\"default\""),
        ("EXISTS (SELECT 'a' COLLATE ci)::text", "\"default\""),
    ] {
        assert_eq!(lines(&mut s, &format!("SELECT COLLATION FOR ({argument})")), [wanted], "{argument}");
    }
}

#[test]
fn custom_rules_sort() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let cases = [
        (
            "&V << w <<< W",
            "V,v,w,W,ẃ,vz,wz,Wa,wa,va,V́,v́,x,VV,wV,Vw,Vv́",
            "v V v́ V́ w W ẃ va wa Wa VV Vv́ Vw wV vz wz x",
        ),
        (
            "&a < x &b < x &a < y < z &y < q",
            "a,á,A,x,y,z,q,b,B,c,ab,ax,ay,xa,ya,qa,za,bx,X,Y",
            "a A á ay ab ax y ya q qa z za b B bx x xa c X Y",
        ),
    ];
    for (i, (rules, words, expected)) in cases.into_iter().enumerate() {
        execute(&mut s, &format!("CREATE COLLATION r{i} (provider = icu, locale = 'und', rules = '{rules}')"));
        let sql = format!("SELECT string_agg(x, ' ' ORDER BY x COLLATE r{i}) FROM unnest('{{{words}}}'::text[]) x");
        assert_eq!(lines(&mut s, &sql), [expected], "{rules}");
    }
    // PostgreSQL accepts these.
    for rules in ["&[before 1]b < x", "&v < x &V < y", "[caseFirst upper]", "&a <<<< b"] {
        let sql = format!("CREATE COLLATION r (provider = icu, locale = 'und', rules = '{rules}')");
        let e = s.simple_query(&sql).expect_err(rules);
        assert_eq!(e.detail.as_deref(), Some("pgarbor-unimplemented: CAT-EXT-04"), "{rules}");
    }
}

#[test]
fn refresh_version_takes_the_actual_version() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE COLLATION old (provider = icu, locale = 'und', version = '1.2.3.4')");
    let version = "SELECT concat_ws('|', collversion, collversion = pg_collation_actual_version(oid)) FROM pg_collation WHERE collname = 'old'";
    assert_eq!(lines(&mut s, version), ["1.2.3.4|f"]);
    execute(&mut s, "ALTER COLLATION old REFRESH VERSION");
    assert_eq!(lines(&mut s, version), ["153.128|t"]);
}

#[test]
fn exclusion_operators_compare_under_the_key_collation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, SETUP);
    execute(&mut s, "CREATE TABLE t (v text COLLATE ci, EXCLUDE USING btree (v WITH =))");
    execute(&mut s, "INSERT INTO t VALUES ('a'), ('b')");
    let e = s.simple_query("INSERT INTO t VALUES ('A')").expect_err("equal under the key's collation");
    assert_eq!(e.sqlstate.code(), "23P01");
}

#[test]
fn a_composite_field_keeps_its_declared_collation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, SETUP);
    execute(&mut s, "CREATE TYPE ct AS (x text COLLATE ci); CREATE DOMAIN dct AS ct");
    execute(&mut s, "CREATE TABLE p(payload ct, d dct); INSERT INTO p VALUES (ROW('a'), ROW('a'))");
    let sql = "SELECT concat_ws('|', (payload).x = 'A', (d).x = 'A', (ROW('a')::ct).x = 'A', pg_collation_for((payload).x)) FROM p";
    assert_eq!(lines(&mut s, sql), ["t|t|t|ci"]);
}

#[test]
fn turkic_lower_case_looks_past_marks_for_the_dot() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE COLLATION tr (provider = icu, locale = 'tr-TR')");
    // PostgreSQL 18.6: the dot above belongs to the I across a cedilla or a mark below, not across an acute.
    let cases = [
        ("I\u{307}", "i"),
        ("I\u{327}\u{307}", "i\u{327}"),
        ("I\u{596}\u{307}", "i\u{596}"),
        ("I\u{301}\u{307}", "\u{131}\u{301}\u{307}"),
        ("Ix\u{307}", "\u{131}x\u{307}"),
        ("\u{130}\u{307}", "i\u{307}"),
        ("I\u{327}\u{307}\u{307}I", "i\u{327}\u{307}\u{131}"),
    ];
    for (input, wanted) in cases {
        let got = lines(&mut s, &format!("SELECT lower('{input}' COLLATE tr)"));
        assert_eq!(got, [wanted], "{input:?}");
    }
}

#[test]
fn initcap_titlecases_in_the_language_of_the_collation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for (name, locale) in [("tr", "tr-TR"), ("az", "az"), ("nl", "nl-NL"), ("en", "en-US")] {
        execute(&mut s, &format!("CREATE COLLATION {name} (provider = icu, locale = '{locale}')"));
    }
    // PostgreSQL 18.6.
    let cases = [
        ("tr", "ISTANBUL izmir iI Ii 1istanbul i9I", "Istanbul \u{130}zmir \u{130}\u{131} Ii 1istanbul \u{130}9\u{131}"),
        ("az", "istanbul", "\u{130}stanbul"),
        ("nl", "ijssel iJ Ij IJ aij 1ij ij1", "IJssel IJ IJ IJ Aij 1ij IJ1"),
        ("en", "istanbul ijssel", "Istanbul Ijssel"),
    ];
    for (collation, input, wanted) in cases {
        let got = lines(&mut s, &format!("SELECT initcap('{input}' COLLATE {collation})"));
        assert_eq!(got, [wanted], "{collation} {input}");
    }
}

#[test]
fn primary_additions_follow_every_string_that_starts_with_the_anchor() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE COLLATION r (provider = icu, locale = 'und', rules = '&a < x')");
    // PostgreSQL 18.6, with U+FFFF, the greatest weight there is.
    let words = [
        "a", "azzz", "a\u{10fffd}", "a\u{fffd}", "a\u{ffff}", "a\u{ffff}a", "a\u{ffff}b", "a\u{ffff}\u{20000}",
        "a\u{ffff}\u{3134a}", "a\u{ffff}\u{ffff}", "a\u{ffff}\u{ffff}\u{ffff}", "x", "xa", "b",
    ];
    let rows_of: Vec<String> = words.iter().rev().map(|w| format!("('{w}')")).collect();
    let sql = format!("SELECT w FROM (VALUES {}) v(w) ORDER BY w COLLATE r", rows_of.join(","));
    assert_eq!(lines(&mut s, &sql), words);
}

#[test]
fn long_runs_of_a_tailored_character_sort() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE COLLATION r (provider = icu, locale = 'und', rules = '&a < x')");
    // Quick only if making a key takes time in proportion to the string.
    let sql = "SELECT concat_ws('|', repeat('x', 300000) < repeat('x', 300000) || 'a' COLLATE r,
        repeat('x', 300000) < 'b' COLLATE r, repeat('x', 300000) > repeat('a', 300000) COLLATE r)";
    assert_eq!(lines(&mut s, sql), ["t|t|t"]);
}

#[test]
fn a_pruned_case_keeps_its_indeterminate_collation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE COLLATION de (provider = icu, locale = 'de'); CREATE COLLATION fr (provider = icu, locale = 'fr');
        CREATE TABLE p(a text COLLATE de, b text COLLATE fr); INSERT INTO p VALUES ('b', 'x'), ('a', 'y'), ('c', 'z')");
    for result in ["CASE WHEN true THEN a ELSE b END", "CASE WHEN false THEN b ELSE a END", "coalesce('q'::text, a, b)"] {
        // PostgreSQL rejects these while analyzing, with 42P21.
        let sql = format!("SELECT a FROM p ORDER BY {result}, a");
        let sorted = s.simple_query(&sql);
        assert!(sorted.is_err_and(|e| e.message.contains("collation")), "{sql}");
    }
    assert_eq!(lines(&mut s, "SELECT CASE WHEN true THEN a ELSE b END FROM p"), ["b", "a", "c"]);
}

#[test]
fn user_operators_reject_an_icu_collation_in_every_comparison_form() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE COLLATION ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false);
        CREATE FUNCTION same(text, text) RETURNS bool LANGUAGE sql IMMUTABLE AS 'SELECT $1 = $2';
        CREATE OPERATOR === (LEFTARG = text, RIGHTARG = text, FUNCTION = same)");
    // PostgreSQL answers true: the body of the function compares under the collation of the call.
    for test in [
        "'A' COLLATE ci === 'a'",
        "'A' COLLATE ci === ANY (ARRAY['a'])",
        "'A' COLLATE ci === ALL (ARRAY['a'])",
        "'A' COLLATE ci === ANY (SELECT 'a'::text)",
    ] {
        let refused = s.simple_query(&format!("SELECT {test}"));
        assert!(refused.is_err_and(|e| e.sqlstate.code() == "0A000"), "{test}");
    }
    assert_eq!(rows(&mut s, "SELECT 'a' === ANY (ARRAY['a'])"), [[Datum::Bool(true)]]);
}

#[test]
fn citext_equality_ignores_the_collation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE EXTENSION citext;
        CREATE COLLATION ai (provider = icu, locale = 'und-u-ks-level1', deterministic = false)");
    let sql = "SELECT concat_ws('|',
            array['e'::citext COLLATE ai] = array['é'::citext],
            array['e'::citext COLLATE ai] IS DISTINCT FROM array['é'::citext],
            array_position(array['é'::citext COLLATE ai], 'e'::citext) IS NULL,
            array['e'::citext COLLATE ai] = array['E'::citext])";
    assert_eq!(lines(&mut s, sql), ["f|t|t|t"]);
    let hashed = "SELECT count(*)::text FROM (SELECT DISTINCT array[v::citext COLLATE ai]
        FROM (VALUES ('e'), ('é'), ('E')) x(v)) d";
    assert_eq!(lines(&mut s, hashed), ["2"]);
}

#[test]
fn returning_lists_of_cte_statements_keep_their_collations() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, SETUP);
    for dml in [
        "INSERT INTO q VALUES (7, 'x') RETURNING (SELECT 'A'::text COLLATE ci) AS s",
        "UPDATE q SET k = k WHERE id = 1 RETURNING (SELECT 'A'::text COLLATE ci) AS s",
        "DELETE FROM q WHERE id = 2 RETURNING (SELECT 'A'::text COLLATE ci) AS s",
        "MERGE INTO q USING (SELECT 3) v(i) ON q.id = v.i WHEN MATCHED THEN UPDATE SET k = k
           RETURNING (SELECT 'A'::text COLLATE ci) AS s",
    ] {
        let sql = format!("WITH w AS ({dml}) SELECT (s = 'a')::text FROM w");
        assert_eq!(lines(&mut s, &sql), ["true"], "{sql}");
    }
}

#[test]
fn set_operations_name_the_collations_that_conflicted_inside_an_arm() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, r#"CREATE TABLE ab(a text COLLATE "C", b text COLLATE "POSIX")"#);
    for sql in [
        "SELECT coalesce(a, b) FROM ab UNION SELECT ''::text",
        "SELECT ''::text UNION SELECT coalesce(a, b) FROM ab",
        "SELECT coalesce(a, b) FROM ab INTERSECT ALL SELECT ''::text",
    ] {
        let e = s.simple_query(sql).unwrap_err();
        let message = r#"collation mismatch between implicit collations "C" and "POSIX""#;
        assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42P21", message), "{sql}");
    }
}

/// PostgreSQL has these indexes; the keys of PGArbor cannot hold their order, so it refuses them.
#[test]
fn btree_indexes_on_nondeterministic_citext_are_refused() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, SETUP);
    execute(
        &mut s,
        "CREATE EXTENSION citext;
         CREATE TABLE c(k citext COLLATE ci, a citext[] COLLATE ci, d citext COLLATE ui, t text COLLATE ci);
         CREATE TABLE later(k citext PRIMARY KEY, a citext[] UNIQUE);
         CREATE COLLATION ai (provider = icu, locale = 'und-u-ks-level1', deterministic = false);
         CREATE TYPE pair AS (x citext COLLATE ai, n int);
         CREATE TYPE pairs AS (p pair[]);
         CREATE DOMAIN paired AS pair;
         CREATE TYPE plain AS (x citext COLLATE ui, y text COLLATE ai);
         CREATE TABLE r(c pair, a pair[], n pairs, d paired, ok plain)",
    );
    for sql in [
        "CREATE INDEX ON c(k)",
        "CREATE INDEX ON c(a)",
        "CREATE UNIQUE INDEX ON c(t, k)",
        "CREATE INDEX ON c((d::text::citext COLLATE ci))",
        "CREATE TABLE p(k citext COLLATE ci PRIMARY KEY)",
        "ALTER TABLE c ADD UNIQUE (a)",
        "ALTER TABLE later ALTER k TYPE citext COLLATE ci",
        "ALTER TABLE later ALTER a TYPE citext[] COLLATE ci",
        "CREATE UNIQUE INDEX ON r(c)",
        "CREATE INDEX ON r(a)",
        "CREATE INDEX ON r(n)",
        "CREATE INDEX ON r(d)",
        "ALTER TABLE r ADD UNIQUE (c)",
    ] {
        let refused = s.simple_query(sql);
        assert!(refused.is_err_and(|e| e.sqlstate.code() == "0A000"), "{sql}");
    }
    execute(&mut s, "CREATE INDEX ON c(d); CREATE INDEX ON c(t); CREATE INDEX ON c(k COLLATE ui); CREATE INDEX ON c USING hash(k)");
    execute(&mut s, "CREATE INDEX ON r(ok)");
}

#[test]
fn a_hash_class_with_an_equality_of_its_own_hashes_with_its_function() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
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
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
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
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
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
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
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
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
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
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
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
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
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
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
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
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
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
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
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
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, SETUP);
    execute(&mut s, "CREATE TABLE r(v text COLLATE ci); INSERT INTO r VALUES ('a')");
    let sql = "WITH RECURSIVE t(v) AS (SELECT v FROM r WHERE pg_collation_for(v) = 'CI' UNION ALL SELECT v FROM t WHERE false)
               SELECT v FROM t";
    assert_eq!(lines(&mut s, sql), ["a"]);
}

#[test]
fn an_undecided_expression_key_keeps_its_collate_clause() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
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
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, SETUP);
    for argument in ["(SELECT q.k COLLATE ci)", "CASE WHEN true THEN (SELECT q.k COLLATE ci) END"] {
        let sql = format!("SELECT count(DISTINCT {argument}) FROM q");
        assert_eq!(rows(&mut s, &sql), vec![vec![Datum::Int8(3)]], "{argument}");
    }
}

#[test]
fn each_pair_of_a_hypothetical_set_aggregate_has_its_own_collation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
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
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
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
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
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
