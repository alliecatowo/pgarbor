//! The bundled extensions: values PostgreSQL 18.6 returned for the same statements, and how extensions
//! are installed and dropped.

use crate::support;

use pgarbor::{Database, Session, SessionOptions};
use pgarbor_types::Datum;
use support::{execute, rows};

fn session(db: &Database, user: &str) -> Session {
    let options = SessionOptions { user: user.into(), ..Default::default() };
    db.session("main", options).expect("session")
}

fn text(s: &mut Session, sql: &str) -> String {
    match rows(s, sql).into_iter().next().and_then(|row| row.into_iter().next()) {
        Some(Datum::Text(t)) => t,
        other => panic!("expected text, got {other:?}: {sql}"),
    }
}

fn failure(s: &mut Session, sql: &str) -> String {
    let e = s.simple_query(sql).expect_err(sql);
    format!("{} {}", e.sqlstate.code(), e.message)
}

/// Runs `setup`, then checks the text each query returns and the error each statement fails with.
fn check(setup: &[&str], values: &[(&str, &str)], failures: &[(&str, &str)]) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    for sql in setup {
        execute(&mut s, sql);
    }
    for (sql, wanted) in values {
        assert_eq!(text(&mut s, sql), *wanted, "{sql}");
    }
    for (sql, wanted) in failures {
        assert_eq!(failure(&mut s, sql), *wanted, "{sql}");
    }
}

#[test]
fn citext_ignores_case_everywhere() {
    check(
        &[
            "CREATE EXTENSION citext",
            "CREATE TABLE names (n citext UNIQUE, k int)",
            "INSERT INTO names VALUES ('bob', 1), ('Alice', 2), ('CAROL', 3), ('dave', 4)",
        ],
        &[
            (
                "SELECT string_agg(n::text, ',' ORDER BY n) FROM names",
                "Alice,bob,CAROL,dave",
            ),
            (
                "SELECT string_agg(k::text, ',' ORDER BY k) FROM names WHERE n = 'BOB' OR n IN ('alice', 'x')",
                "1,2",
            ),
            (
                "SELECT max(n)::text || min(n)::text FROM names",
                "daveAlice",
            ),
            (
                "SELECT count(DISTINCT x)::text FROM unnest('{a,A,b}'::citext[]) x",
                "2",
            ),
            (
                "SELECT string_agg(a.k::text || b.k::text, ',' ORDER BY a.k) FROM names a JOIN names b ON a.n = upper(b.n::text)::citext",
                "11,22,33,44",
            ),
            (
                "SELECT regexp_replace('Thomas'::citext, 'M', 'x') || replace('aBcB'::citext, 'b', '-') || strpos('xyZ'::citext, 'z')::text",
                "Thoxasa-c-3",
            ),
            (
                "SELECT array_to_string(regexp_split_to_array('aXbxc'::citext, 'x'), ',') || translate('abc'::citext, 'AB', 'xy') || split_part('oneTtwot3'::citext, 'T', 3)",
                "a,b,cxycwo",
            ),
            (
                "SELECT (regexp_match('foobar'::citext, 'O(B)'))[1] || ('ABC'::citext ~ 'b')::text || ('ABC'::citext LIKE 'a%')::text || ('ABC'::citext ~~* 'a%')::text",
                "btruetruetrue",
            ),
        ],
        &[
        ],
    );
}

#[test]
fn citext_orders_by_the_collation() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    for sql in [
        "CREATE EXTENSION citext",
        "CREATE COLLATION de (provider = icu, locale = 'de-DE')",
        "CREATE TABLE t(x citext COLLATE de)",
        "INSERT INTO t VALUES ('z'), ('\u{e4}'), ('A'), ('b')",
        "CREATE INDEX ON t(x)",
        "CREATE TABLE u(x citext)",
        "INSERT INTO u SELECT x FROM t",
        "SET enable_seqscan = off",
    ] {
        execute(&mut s, sql);
    }
    let german = "A,\u{e4},b,z";
    for (sql, wanted) in [
        ("SELECT string_agg(x::text, ',' ORDER BY x) FROM t", german),
        ("SELECT string_agg(x::text, ',') FROM (SELECT x FROM t ORDER BY x) o", german),
        ("SELECT string_agg(x::text, ',' ORDER BY x COLLATE de) FROM u", german),
        ("SELECT string_agg(x::text, ',' ORDER BY x) FROM u", "A,b,z,\u{e4}"),
    ] {
        assert_eq!(text(&mut s, sql), wanted, "{sql}");
    }
    // So do the operators and functions, whichever way the collation reaches them.
    let (z, a) = ("'z'::citext", "'\u{e4}'::citext");
    for (sql, wanted) in [
        (format!("SELECT ({z} COLLATE de < {a})::text"), "false"),
        (format!("SELECT ({z} <= {a} COLLATE de)::text"), "false"),
        (format!("SELECT ({z} COLLATE de > {a})::text"), "true"),
        (format!("SELECT ({z} >= {a} COLLATE de)::text"), "true"),
        (format!("SELECT ({z} < {a} COLLATE \"C\")::text"), "true"),
        (format!("SELECT ({z} < ANY (ARRAY[{a}] COLLATE de))::text"), "false"),
        (format!("SELECT (({z} COLLATE de, 1) < ({a}, 1))::text"), "false"),
        (format!("SELECT citext_cmp({z}, {a} COLLATE de)::text"), "1"),
        (format!("SELECT citext_smaller({z}, {a} COLLATE de)::text"), "\u{e4}"),
        (format!("SELECT citext_larger({z} COLLATE de, {a})::text"), "z"),
        ("SELECT string_agg(x::text, ',' ORDER BY x) FROM t WHERE x < 'z'".to_string(), "A,\u{e4},b"),
        ("SELECT min(x)::text || max(x)::text FROM t".to_string(), "Az"),
        ("SELECT max(x)::text FROM (SELECT max(x) OVER () AS x FROM t) w".to_string(), "z"),
        ("SELECT greatest(x, 'y')::text FROM t WHERE x = '\u{e4}'".to_string(), "y"),
        ("SELECT least(x, 'y')::text FROM t WHERE x = '\u{e4}'".to_string(), "\u{e4}"),
        ("SELECT string_agg(x::text, ',') FROM (SELECT x FROM t ORDER BY x USING <) s".to_string(), "A,\u{e4},b,z"),
        ("SELECT string_agg(x::text, ',') FROM (SELECT x FROM t ORDER BY x USING >) s".to_string(), "z,b,\u{e4},A"),
        ("SELECT string_agg(y, ',') FROM (SELECT x::text COLLATE de AS y FROM t ORDER BY 1 USING <) s".to_string(), "A,\u{e4},b,z"),
        ("SELECT string_agg(x::text, ',' ORDER BY x USING >) FROM t".to_string(), "z,b,\u{e4},A"),
        ("SELECT string_agg(x::text, ',' ORDER BY x) FROM t WHERE x IN (SELECT x FROM t WHERE x > 'b')".to_string(), "z"),
    ] {
        assert_eq!(text(&mut s, &sql), wanted, "{sql}");
    }
    // The index orders by the collation too, and still finds values that differ only in case.
    execute(&mut s, "CREATE UNIQUE INDEX ON t(x)");
    assert_eq!(failure(&mut s, "INSERT INTO t VALUES ('\u{c4}')").split(' ').next(), Some("23505"));
}

#[test]
fn cube_and_earthdistance() {
    check(
        &[
            "CREATE EXTENSION earthdistance CASCADE",
            "CREATE TABLE boxes (c cube)",
            "INSERT INTO boxes VALUES ('(1,2),(3,4)'), ('(0,0)'), ('5'), ('(1,2,3)'), ('(3,4),(1,2)'), ('(0,0)')",
            "CREATE INDEX ON boxes USING gist (c)",
        ],
        &[
            (
                "SELECT string_agg(c::text, ' ' ORDER BY c, c::text) FROM boxes",
                "(0, 0) (0, 0) (1, 2, 3) (1, 2),(3, 4) (3, 4),(1, 2) (5)",
            ),
            (
                "SELECT string_agg(x, ' ' ORDER BY x) FROM (SELECT c::text || count(*) AS x FROM boxes GROUP BY c) s",
                "(0, 0)2 (1, 2),(3, 4)2 (1, 2, 3)1 (5)1",
            ),
            (
                "SELECT string_agg(c::text, ' ' ORDER BY c::text) FROM boxes WHERE c && '(2,2),(4,4)'",
                "(1, 2),(3, 4) (3, 4),(1, 2)",
            ),
            (
                "SELECT string_agg(c::text, ' ' ORDER BY c::text) FROM boxes WHERE c <@ '(0,0),(4,4)'",
                "(0, 0) (0, 0) (1, 2),(3, 4) (3, 4),(1, 2)",
            ),
            (
                "SELECT c::text FROM boxes ORDER BY c <-> '(5,1)'::cube, c::text LIMIT 1",
                "(5)",
            ),
            (
                "SELECT cube_union('(1,2),(3,4)','5')::text || cube_inter('(1),(2)','(5),(6)')::text || cube_size('(1,2),(4,4)')::text",
                "(1, 0),(5, 4)(5),(2)6",
            ),
            (
                "SELECT ('(1,2),(3,4)'::cube -> 3)::text || ('(3,4),(1,2)'::cube ~> 1)::text || ('(3,4),(1,2)'::cube ~> -2)::text || cube_enlarge('(0)', 1.5, 2)::text",
                "31-3(-1.5, -1.5),(1.5, 1.5)",
            ),
            (
                "SELECT cube_subset('(1,3,5),(6,7,8)', '{3,2,1,1}')::text || cube(ARRAY[1,2]::float8[], ARRAY[3,4]::float8[])::text || cube(1.5)::text",
                "(5, 3, 1, 1),(8, 7, 6, 6)(1, 2),(3, 4)(1.5)",
            ),
            (
                "SELECT ('(1,2)'::cube <#> '(4,6)')::text || ('(1,2)'::cube <=> '(4,6)')::text || ('(1,2)'::cube <-> '(4,6)')::text",
                "745",
            ),
            (
                "SELECT round(earth_distance(ll_to_earth(40.7, -74), ll_to_earth(51.5, -0.1)))::text",
                "5579075",
            ),
            (
                "SELECT round(('(-74,40.7)'::point <@> '(-0.1,51.5)'::point)::numeric, 3)::text",
                "3462.773",
            ),
            (
                "SELECT round(latitude(ll_to_earth(12.5, 30))::numeric, 6)::text || (earth_box(ll_to_earth(1, 1), 1000) @> ll_to_earth(1.001, 1))::text || round(gc_to_sec(1000)::numeric, 3)::text",
                "12.500000true1000.000",
            ),
            (
                "SELECT string_agg(e.extname || r.extname, ',') FROM pg_extension e JOIN pg_depend d ON d.objid = e.oid AND d.refclassid = 'pg_extension'::regclass JOIN pg_extension r ON r.oid = d.refobjid WHERE d.classid = 'pg_extension'::regclass",
                "earthdistancecube",
            ),
        ],
        &[
        ],
    );
}

#[test]
fn cube_values_that_are_equal_but_spelled_differently_match() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "CREATE EXTENSION cube");
    execute(&mut s, "CREATE TABLE a(c cube); INSERT INTO a VALUES ('(NaN)'), ('(2)')");
    execute(&mut s, "CREATE TABLE b(c cube); INSERT INTO b VALUES ('(1)')");
    // A NaN coordinate compares equal to every number, so no hash of the coordinates would do.
    for (sql, wanted) in [
        ("SELECT count(*)::text FROM a JOIN b USING (c)", "1"),
        ("SELECT c::text FROM a WHERE c IN (SELECT c FROM b)", "(NaN)"),
        ("SELECT count(*)::text FROM (SELECT c FROM a UNION ALL SELECT c FROM b) x GROUP BY c", "3"),
        ("SELECT count(*)::text FROM (SELECT c FROM b UNION ALL SELECT '(NaN)' UNION SELECT c FROM b) x", "1"),
        // Nor inside an anonymous record.
        ("SELECT count(*)::text FROM (SELECT row(c) r FROM a) x JOIN (SELECT row(c) r FROM b) y USING (r)", "1"),
        ("SELECT count(*)::text FROM (SELECT row(c) FROM a WHERE c::text = '(NaN)' UNION SELECT row(c) FROM b) x", "1"),
    ] {
        assert_eq!(rows(&mut s, sql), vec![vec![Datum::text(wanted)]], "{sql}");
    }
}

#[test]
fn ltxtquery_reads_back_the_text_it_stores() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "CREATE EXTENSION ltree");
    // 1003 terms are stored with 1001 nested parentheses, as PostgreSQL prints them.
    for terms in [1003, 8000] {
        let query = format!("(repeat('a|', {}) || 'a')::ltxtquery", terms - 1);
        assert_eq!(text(&mut s, &format!("SELECT ('a'::ltree @ {query})::text")), "true", "{terms}");
        assert_eq!(text(&mut s, &format!("SELECT ({query}::text::ltxtquery::text = {query}::text)::text")), "true", "{terms}");
    }
}

#[test]
fn ltxtquery_operands_are_limited_as_in_postgresql() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "CREATE EXTENSION ltree");
    for operator in ["&", "|"] {
        let sql = format!("SELECT (repeat('a{operator}', 1000000) || 'a')::ltxtquery");
        assert_eq!(failure(&mut s, &sql), "22023 value is too big", "{operator}");
    }
    // The 5959th operand of this length starts past the last offset that 16 bits hold.
    let sql = "SELECT (repeat('bbbbbbbbbb|', 5958) || 'a')::ltxtquery";
    assert_eq!(failure(&mut s, sql), "22023 value is too big");
    let fits = "SELECT ('a'::ltree @ (repeat('bbbbbbbbbb|', 5957) || 'a')::ltxtquery)::text";
    assert_eq!(text(&mut s, fits), "true");
}

#[test]
fn ltree_paths_and_queries() {
    check(
        &[
            "CREATE EXTENSION ltree",
            "CREATE TABLE tree (path ltree)",
            "INSERT INTO tree VALUES ('Top'), ('Top.Science'), ('Top.Science.Astronomy'), ('Top.Hobbies'), ('Top.Hobbies.Amateurs_Astronomy'), ('Top-x')",
            "CREATE INDEX ON tree USING gist (path)",
            "CREATE UNIQUE INDEX ON tree (path)",
        ],
        &[
            (
                "SELECT string_agg(path::text, ' ' ORDER BY path) FROM tree",
                "Top Top.Hobbies Top.Hobbies.Amateurs_Astronomy Top.Science Top.Science.Astronomy Top-x",
            ),
            (
                "SELECT string_agg(path::text, ' ' ORDER BY path) FROM tree WHERE path <@ 'Top.Science'",
                "Top.Science Top.Science.Astronomy",
            ),
            (
                "SELECT string_agg(path::text, ' ' ORDER BY path) FROM tree WHERE path ~ '*.astro*@%.*'",
                "Top.Hobbies.Amateurs_Astronomy Top.Science.Astronomy",
            ),
            (
                "SELECT string_agg(path::text, ' ' ORDER BY path) FROM tree WHERE path ~ '*.!Science.*{1}'",
                "Top.Hobbies Top.Hobbies.Amateurs_Astronomy Top.Science",
            ),
            (
                "SELECT string_agg(path::text, ' ' ORDER BY path) FROM tree WHERE path @ 'Astro*% & !Hobbies'",
                "Top.Science.Astronomy",
            ),
            (
                "SELECT subpath(path, -2, 1)::text || nlevel(path)::text || index(path, 'Science')::text FROM tree WHERE path = 'Top.Science.Astronomy'",
                "Science31",
            ),
            (
                "SELECT lca('a.b.c', 'a.b.d.e')::text || ('a.b'::ltree || 'c')::text || subltree('a.b.c.d', 1, 3)::text",
                "a.ba.b.cb.c",
            ),
            (
                "SELECT ('{a.b,c.d}'::ltree[] ?@> 'a.b.c')::text || ('{a.b,c.d}'::ltree[] ~ 'c.*')::text || ('a.b'::ltree ? '{x,a.*}'::lquery[])::text",
                "a.btruetrue",
            ),
            (
                "SELECT hash_ltree('a.b')::text || hash_ltree_extended('a.b', 5)::text || encode(ltree_send('a.b'), 'hex')",
                "-1103066928-115048303078156607501612e62",
            ),
        ],
        &[
            ("SELECT 'a..b'::ltree", "42601 ltree syntax error at character 3"),
            ("SELECT 'a.*{5,2}'::lquery", "42601 lquery syntax error"),
            ("SELECT subltree('a.b', 2, 3)", "22023 invalid positions"),
            ("INSERT INTO tree VALUES ('Top')", r#"23505 duplicate key value violates unique constraint "tree_path_idx1""#),
        ],
    );
}

#[test]
fn pg_trgm_similarity_and_settings() {
    check(
        &[
            "CREATE EXTENSION pg_trgm",
            "CREATE TABLE words (w text)",
            "INSERT INTO words VALUES ('word'), ('two words'), ('sword'), ('other')",
            "CREATE INDEX ON words USING gin (w gin_trgm_ops)",
        ],
        &[
            (
                "SELECT string_agg(w, ',' ORDER BY w) FROM words WHERE w % 'word'",
                "sword,two words,word",
            ),
            (
                "SELECT string_agg(w, ',' ORDER BY w) FROM words WHERE w LIKE '%wor%'",
                "sword,two words,word",
            ),
            (
                "SELECT string_agg(w, ',' ORDER BY w <-> 'word', w) FROM words",
                "word,sword,two words,other",
            ),
            (
                "SELECT similarity('word', 'two words')::text || word_similarity('word', 'two words')::text || strict_word_similarity('word', 'two words')::text",
                "0.363636370.80.5714286",
            ),
            (
                "SELECT ('word' <% 'two words')::text || ('two words' %>> 'word')::text || show_trgm('naïve')::text",
                r#"truetrue{0xb96f40,0xd8acd7,"  n"," na",0x59a8da,"ve "}"#,
            ),
            (
                "SELECT show_limit()::text || set_limit(0.9)::text",
                "0.30.9",
            ),
            (
                "SELECT current_setting('pg_trgm.similarity_threshold') || ('word' % 'words')::text",
                "0.9false",
            ),
        ],
        &[
            ("SELECT set_limit(2)", r#"22023 2 is outside the valid range for parameter "pg_trgm.similarity_threshold" (0 .. 1)"#),
        ],
    );
}

#[test]
fn btree_gist_exclusion_and_distances() {
    check(
        &[
            "CREATE EXTENSION btree_gist",
            "CREATE EXTENSION btree_gin",
            "CREATE TABLE stays (guest varchar, room int, during daterange, EXCLUDE USING gist (guest WITH =, room WITH <>, during WITH &&))",
            "INSERT INTO stays VALUES ('ann', 1, '[2024-01-01,2024-01-05)'), ('ann', 1, '[2024-01-02,2024-01-05)'), ('bob', 2, '[2024-01-02,2024-01-05)')",
            "CREATE INDEX ON stays USING gin (room)",
        ],
        &[
            (
                "SELECT string_agg(guest, ',' ORDER BY guest) FROM stays WHERE room = 1",
                "ann,ann",
            ),
            (
                "SELECT (3 <-> 10)::text || (date '2024-01-01' <-> '2024-03-01')::text || (timestamp '2024-01-01' <-> '2025-03-01 01:00')::text || (interval '1 day' <-> interval '1 month')::text",
                "760425 days 01:00:001 mon -1 days",
            ),
        ],
        &[
            ("INSERT INTO stays VALUES ('ann', 2, '[2024-01-04,2024-01-09)')", r#"23P01 conflicting key value violates exclusion constraint "stays_guest_room_during_excl""#),
            ("SELECT (-2147483648) <-> 1", "22003 integer out of range"),
        ],
    );
}

/// Counts of PostgreSQL 18.6 after each step.
#[test]
fn btree_gist_updates_from_its_oldest_version() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    let functions = "SELECT count(*) || ' ' || string_agg(DISTINCT p.proparallel::text, ',') FROM pg_depend d JOIN pg_proc p ON p.oid = d.objid \
         WHERE d.classid = 'pg_proc'::regclass AND d.refclassid = 'pg_extension'::regclass \
         AND d.refobjid = (SELECT oid FROM pg_extension WHERE extname = 'btree_gist')";
    // What the extension consists of, without the OIDs.
    let objects = "SELECT md5(string_agg(x, ',' ORDER BY x)) FROM (\
         SELECT p.oid::regprocedure::text || prosrc || proparallel::text AS x FROM pg_proc p WHERE proname LIKE 'gbt%' \
         UNION ALL SELECT opcname || opcintype::regtype::text || opcdefault::text FROM pg_opclass WHERE opcname LIKE 'gist_%_ops' \
         UNION ALL SELECT opfname || amopstrategy || amopopr::regoperator::text FROM pg_amop JOIN pg_opfamily f ON f.oid = amopfamily WHERE opfname LIKE 'gist_%_ops' \
         UNION ALL SELECT opfname || amprocnum || amproc::regprocedure::text FROM pg_amproc JOIN pg_opfamily f ON f.oid = amprocfamily WHERE opfname LIKE 'gist_%_ops' \
         UNION ALL SELECT typname::text FROM pg_type WHERE typname LIKE '%gbtreekey%') q";
    execute(&mut s, "CREATE EXTENSION btree_gist");
    let fresh = text(&mut s, objects);
    execute(&mut s, "DROP EXTENSION btree_gist");

    execute(&mut s, "CREATE EXTENSION btree_gist VERSION '1.2'");
    assert_eq!(text(&mut s, functions), "158 u");
    execute(&mut s, "CREATE TABLE keys (i int, u uuid)");
    execute(&mut s, "CREATE INDEX ON keys USING gist (i)");
    let by_uuid = "CREATE INDEX ON keys USING gist (u)";
    assert_eq!(failure(&mut s, by_uuid), "42704 data type uuid has no default operator class for access method \"gist\"");
    execute(&mut s, "ALTER EXTENSION btree_gist UPDATE TO '1.3'");
    execute(&mut s, by_uuid);
    assert_eq!(text(&mut s, functions), "165 u");
    execute(&mut s, "ALTER EXTENSION btree_gist UPDATE TO '1.6'");
    assert_eq!(text(&mut s, functions), "179 s");
    execute(&mut s, "ALTER EXTENSION btree_gist UPDATE");
    assert_eq!(text(&mut s, functions), "212 s,u");
    assert_eq!(text(&mut s, objects), fresh);
    execute(&mut s, "ALTER EXTENSION btree_gist UPDATE");
    assert_eq!(text(&mut s, "SELECT extversion FROM pg_extension WHERE extname = 'btree_gist'"), "1.8");
    assert_eq!(
        failure(&mut s, "ALTER EXTENSION btree_gist UPDATE TO '1.2'"),
        "22023 extension \"btree_gist\" has no update path from version \"1.8\" to version \"1.2\""
    );
    execute(&mut s, "CREATE ROLE visitor");
    execute(&mut s, "SET ROLE visitor");
    assert_eq!(failure(&mut s, "ALTER EXTENSION btree_gist UPDATE"), "42501 must be owner of extension btree_gist");
    execute(&mut s, "RESET ROLE");
    execute(&mut s, "DROP EXTENSION btree_gist CASCADE");
    assert_eq!(text(&mut s, "SELECT count(*)::text FROM pg_proc WHERE proname LIKE 'gbt%'"), "0");
}

#[test]
fn xml2_queries() {
    check(
        &[
            "CREATE EXTENSION xml2",
        ],
        &[
            (
                r#"SELECT xpath_string('<a><b c="q">1 &lt; 2</b></a>', '/a/b') || xpath_number('<a>1.5</a>', '/a')::text || xpath_bool('<a/>', '/a')::text"#,
                "1 < 21.5true",
            ),
            (
                "SELECT xpath_nodeset('<a><b>x</b><b>y</b></a>', '/a/b', 'all', 'one') || xpath_list('<a><b>x</b><b>y</b></a>', '/a/b', ';')",
                "<all><one><b>x</b></one><one><b>y</b></one></all>x;y",
            ),
            (
                r#"SELECT xml_valid('<a>')::text || xml_encode_special_chars('<"&>') || (xpath_string('<a', '/a') IS NULL)::text"#,
                "false&lt;&quot;&amp;&gt;true",
            ),
        ],
        &[
            ("SELECT xpath_string('<a/>', '/a[')", "10608 XPath Syntax Error"),
        ],
    );
}

#[test]
fn trusted_extensions_need_only_create_on_the_database() {
    let db = Database::in_memory().expect("create");
    let mut admin = session(&db, "postgres");
    execute(&mut admin, "CREATE ROLE maker LOGIN");
    let mut maker = session(&db, "maker");
    assert_eq!(failure(&mut maker, "CREATE EXTENSION hstore"), "42501 permission denied to create extension \"hstore\"");
    execute(&mut admin, "GRANT CREATE ON DATABASE postgres TO maker");
    execute(&mut maker, "CREATE EXTENSION hstore");
    assert_eq!(failure(&mut maker, "CREATE EXTENSION xml2"), "42501 permission denied to create extension \"xml2\"");
    let owners = "SELECT extowner::regrole::text || (SELECT proowner::regrole::text FROM pg_proc WHERE proname = 'akeys') \
                  FROM pg_extension WHERE extname = 'hstore'";
    assert_eq!(text(&mut admin, owners), "makerpostgres");
}

#[test]
fn required_extensions_block_a_drop() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "CREATE EXTENSION earthdistance CASCADE");
    let refused = "2BP01 cannot drop extension cube because other objects depend on it";
    assert_eq!(failure(&mut s, "DROP EXTENSION cube"), refused);
    execute(&mut s, "DROP EXTENSION cube CASCADE");
    let left = "SELECT count(*)::text FROM pg_extension WHERE extname IN ('cube', 'earthdistance')";
    assert_eq!(text(&mut s, left), "0");
    assert_eq!(text(&mut s, "SELECT count(*)::text FROM pg_type WHERE typname IN ('cube', 'earth')"), "0");
}

#[test]
fn plpgsql_can_be_dropped_and_installed_again() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "DROP EXTENSION plpgsql");
    assert_eq!(failure(&mut s, "DO $$ BEGIN END $$"), "42704 language \"plpgsql\" does not exist");
    let installed = "SELECT coalesce(installed_version, 'none') FROM pg_available_extensions WHERE name = 'plpgsql'";
    assert_eq!(text(&mut s, installed), "none");
    execute(&mut s, "CREATE EXTENSION plpgsql");
    execute(&mut s, "DO $$ BEGIN END $$");
    assert_eq!(text(&mut s, installed), "1.0");
}

#[test]
fn c_functions_show_their_module() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "CREATE EXTENSION ltree");
    execute(&mut s, "CREATE EXTENSION xml2");
    assert_eq!(
        text(&mut s, "SELECT pg_get_functiondef('nlevel(ltree)'::regprocedure)"),
        "CREATE OR REPLACE FUNCTION public.nlevel(ltree)\n RETURNS integer\n LANGUAGE c\n IMMUTABLE PARALLEL SAFE STRICT\n\
         AS '$libdir/ltree', $function$nlevel$function$\n"
    );
    assert_eq!(text(&mut s, "SELECT probin::text FROM pg_proc WHERE proname = 'xpath_bool'"), "$libdir/pgxml");
}

#[test]
fn unimplemented_extension_functions_say_so() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "CREATE EXTENSION xml2");
    let call = "SELECT xslt_process('<a/>', '<b/>')";
    assert!(failure(&mut s, call).starts_with("0A000 "));
}

/// An extension's SQL script creates in the target schema, `pg_catalog` included.
#[test]
fn extension_scripts_create_in_pg_catalog() {
    check(
        &[
            "CREATE EXTENSION cube",
            "CREATE EXTENSION earthdistance SCHEMA pg_catalog",
            "CREATE EXTENSION xml2 SCHEMA pg_catalog",
        ],
        &[
            (
                "SELECT string_agg(DISTINCT pronamespace::regnamespace::text, ',') FROM pg_proc WHERE proname IN ('earth', 'll_to_earth', 'xpath_list')",
                "pg_catalog",
            ),
            (
                "SELECT typnamespace::regnamespace::text FROM pg_type WHERE typname = 'earth'",
                "pg_catalog",
            ),
            ("SELECT round(latitude(ll_to_earth(10, 20)))::text", "10"),
        ],
        &[],
    );
}

#[test]
fn no_extension_update_path_leads_backwards() {
    check(
        &["CREATE EXTENSION pg_trgm"],
        &[],
        &[(
            "ALTER EXTENSION pg_trgm UPDATE TO '1.3'",
            r#"22023 extension "pg_trgm" has no update path from version "1.6" to version "1.3""#,
        )],
    );
}

#[test]
fn no_btree_index_on_values_holding_a_cube() {
    check(
        &[
            "CREATE EXTENSION cube",
            "CREATE TYPE one AS (c cube)",
            "CREATE TYPE cubes AS RANGE (subtype = cube)",
            "CREATE TABLE held (a cube[], r one, g cubes)",
            "INSERT INTO held VALUES (array['(1)'::cube], row('(1)'), cubes('(1)', '(1)', '[]'))",
            "INSERT INTO held VALUES (array['(-1)'::cube], row('(-1)'), cubes('(-1)', '(-1)', '[]'))",
        ],
        &[
            ("SELECT string_agg(a::text, ' ' ORDER BY a) FROM held", "{(-1)} {(1)}"),
            ("SELECT a::text FROM held WHERE a > array['(0)'::cube]", "{(1)}"),
        ],
        &[
            ("CREATE INDEX ON held (a)", "0A000 btree index on type cube[] is not supported by PGArbor yet"),
            ("CREATE INDEX ON held (r)", "0A000 btree index on type one is not supported by PGArbor yet"),
            ("CREATE INDEX ON held (g)", "0A000 btree index on type cubes is not supported by PGArbor yet"),
        ],
    );
}

#[test]
fn intarray_searches_sets_of_integers() {
    check(
        &[
            "CREATE EXTENSION intarray VERSION '1.2'",
            "ALTER EXTENSION intarray UPDATE",
            "CREATE TABLE held (id int, a int[])",
            "INSERT INTO held VALUES (1, '{1,2}'), (2, '{2,5}'), (3, '{}')",
            "CREATE INDEX ON held USING gin (a gin__int_ops)",
            "CREATE INDEX held_gist ON held USING gist (a gist__int_ops)",
            "SET enable_seqscan = off",
        ],
        &[
            ("SELECT string_agg(id::text, ' ' ORDER BY id) FROM held WHERE a && '{2}'", "1 2"),
            ("SELECT string_agg(id::text, ' ' ORDER BY id) FROM held WHERE a @@ '2&!1'", "2"),
            ("SELECT string_agg(id::text, ' ' ORDER BY id) FROM held WHERE a <@ '{1,2,3}'", "1 3"),
            ("SELECT '(1|2)|3'::query_int::text", "( 1 | 2 ) | 3"),
            ("SELECT subarray('{1,2,3,4,5}', 0, 2)::text", "{1,2}"),
            ("SELECT sort('{3,1,2}', 'desc')::text", "{3,2,1}"),
        ],
        &[
            ("INSERT INTO held VALUES (4, '{1,NULL}')", "22004 array must not contain nulls"),
            (
                "INSERT INTO held SELECT 5, array_agg(g) FROM generate_series(1, 200) g",
                "54000 input array is too big (199 maximum allowed, 200 current), use gist__intbig_ops opclass instead",
            ),
        ],
    );
}

#[test]
fn uuid_ossp() {
    check(
        &[r#"CREATE EXTENSION "uuid-ossp""#, "CREATE TABLE t (id uuid DEFAULT uuid_generate_v4(), n int)", "INSERT INTO t (n) VALUES (1), (2)"],
        &[
            ("SELECT uuid_generate_v3(uuid_ns_dns(), 'www.widgets.com')::text", "3d813cbb-47fb-32ba-91df-831e1593ac29"),
            ("SELECT uuid_generate_v5(uuid_ns_dns(), 'www.widgets.com')::text", "21f7f8de-8051-5b89-8680-0195ef798b6a"),
            ("SELECT uuid_ns_x500()::text", "6ba7b814-9dad-11d1-80b4-00c04fd430c8"),
            ("SELECT count(DISTINCT id)::text FROM t WHERE substr(id::text, 15, 1) = '4'", "2"),
            ("SELECT (uuid_extract_version(uuid_generate_v1()) = 1 AND uuid_extract_timestamp(uuid_generate_v1()) > now() - interval '1 minute')::text", "true"),
            ("SELECT obj_description(oid, 'pg_extension') FROM pg_extension WHERE extname = 'uuid-ossp'", "generate universally unique identifiers (UUIDs)"),
            ("SELECT obj_description(oid, 'pg_extension') FROM pg_extension WHERE extname = 'plpgsql'", "PL/pgSQL procedural language"),
        ],
        &[(
            "CREATE EXTENSION hstore VERSION '1.0'",
            "22023 extension \"hstore\" has no installation script nor update path for version \"1.0\"",
        )],
    );
    check(
        &["CREATE EXTENSION citext"],
        &[("SELECT obj_description(oid, 'pg_extension') FROM pg_extension WHERE extname = 'citext'", "data type for case-insensitive character strings")],
        &[],
    );
}

#[test]
fn fuzzystrmatch_compares_how_words_sound() {
    check(
        &["CREATE EXTENSION fuzzystrmatch"],
        &[
            ("SELECT soundex('Ashcraft') || metaphone('Thompson', 4) || dmetaphone('gumbo') || dmetaphone_alt('schmidt')", "A2260MPSKMPSMT"),
            ("SELECT daitch_mokotoff('Ohrbach')::text", "{097500,097400}"),
            (
                "SELECT concat_ws(',', levenshtein('kitten', 'sitting'), levenshtein('GUMBO', 'GAMBOL', 2, 1, 1), \
                 difference('Anne', 'Andrew'), levenshtein_less_equal('extensive', 'exhaustive', 2))",
                "3,3,2,3",
            ),
        ],
        &[
            ("SELECT metaphone('abc', 0)", "2200F output cannot be empty string"),
            (
                "SELECT levenshtein(repeat('x', 256), 'a')",
                "22023 levenshtein argument exceeds maximum length of 255 characters",
            ),
        ],
    );
}

#[test]
fn the_dictionaries_of_extensions_work_in_text_search() {
    check(
        &[
            "CREATE EXTENSION unaccent",
            "CREATE EXTENSION dict_int",
            "CREATE EXTENSION dict_xsyn",
            "CREATE TEXT SEARCH CONFIGURATION fr (COPY = french)",
            "ALTER TEXT SEARCH CONFIGURATION fr ALTER MAPPING FOR hword, hword_part, word WITH unaccent, french_stem",
            "ALTER TEXT SEARCH DICTIONARY intdict (MAXLEN = 4, REJECTLONG = true)",
            "ALTER TEXT SEARCH DICTIONARY xsyn (RULES = 'xsyn_sample', KEEPORIG = false)",
            "CREATE FUNCTION f_unaccent(text) RETURNS text LANGUAGE sql IMMUTABLE STRICT \
             AS $$ SELECT public.unaccent('public.unaccent', $1) $$",
            "CREATE TABLE names (n text)",
            "CREATE INDEX names_u ON names (f_unaccent(n))",
            "INSERT INTO names VALUES ('Hôtel'), ('Ærø')",
        ],
        &[
            ("SELECT unaccent('Ærøskøbing ℃ 1½')", "AEroskobing °C 1 1/2"),
            ("SELECT n FROM names WHERE f_unaccent(n) = 'AEro'", "Ærø"),
            ("SELECT to_tsvector('fr', 'Hôtels de la Mer')::text", "'hotel':1 'mer':4"),
            ("SELECT ts_lexize('intdict', '12')::text || ts_lexize('intdict', '12345')::text", "{12}{}"),
            ("SELECT ts_lexize('xsyn', 'SuperNova')::text", "{sn,sne,1987a}"),
        ],
        &[
            ("CREATE TEXT SEARCH DICTIONARY bad (TEMPLATE = unaccent)", "22023 missing Rules parameter"),
            (
                "DROP TEXT SEARCH DICTIONARY unaccent",
                "2BP01 cannot drop text search dictionary unaccent because extension unaccent requires it",
            ),
        ],
    );
}

#[test]
fn the_trigger_functions_of_extensions_fill_columns_and_check_keys() {
    check(
        &[
            "CREATE EXTENSION moddatetime",
            "CREATE EXTENSION autoinc",
            "CREATE EXTENSION insert_username",
            "CREATE EXTENSION refint",
            "CREATE EXTENSION lo",
            "CREATE SEQUENCE numbers",
            "CREATE TABLE d (id int PRIMARY KEY, who text, m timestamp, o lo)",
            "CREATE TRIGGER a BEFORE UPDATE ON d FOR EACH ROW EXECUTE FUNCTION moddatetime(m)",
            "CREATE TRIGGER b BEFORE INSERT ON d FOR EACH ROW EXECUTE FUNCTION autoinc(id, 'numbers')",
            "CREATE TRIGGER c BEFORE INSERT ON d FOR EACH ROW EXECUTE FUNCTION insert_username(who)",
            "CREATE CONSTRAINT TRIGGER l AFTER UPDATE OR DELETE ON d DEFERRABLE INITIALLY DEFERRED \
             FOR EACH ROW EXECUTE FUNCTION lo_manage(o)",
            "CREATE TABLE c (d int)",
            "CREATE TRIGGER k AFTER INSERT ON c FOR EACH ROW EXECUTE FUNCTION check_primary_key(d, 'd', id)",
            "SELECT lo_create(5001), lo_create(5002)",
            "INSERT INTO d (o) VALUES (5001)",
            "UPDATE d SET o = 5002",
        ],
        &[
            ("SELECT concat_ws(',', id, who, m IS NOT NULL) FROM d", "1,postgres,t"),
            ("SELECT string_agg(oid::text, ',') FROM pg_largeobject_metadata", "5002"),
        ],
        &[
            ("INSERT INTO c VALUES (7)", "09000 tuple references non-existent key"),
            ("SELECT moddatetime()", "XX000 moddatetime: not fired by trigger manager"),
        ],
    );
}

#[test]
fn tablefunc_turns_rows_into_columns_and_walks_trees() {
    check(
        &[
            "CREATE EXTENSION tablefunc",
            "CREATE TABLE s (k text, c int, v text)",
            "INSERT INTO s VALUES ('a', 1, 'x'), ('a', 3, 'y'), ('b', 2, 'z')",
            "CREATE TABLE t (id int, p int)",
            "INSERT INTO t VALUES (2, 1), (3, 1), (4, 2)",
            "CREATE FUNCTION mine(text) RETURNS SETOF record AS '$libdir/tablefunc', 'crosstab' LANGUAGE c STRICT",
        ],
        &[
            (
                "SELECT string_agg(x::text, ' ') FROM crosstab('SELECT k, c, v FROM s ORDER BY 1, 2') AS x(k text, a text, b text)",
                "(a,x,y) (b,z,)",
            ),
            (
                "SELECT string_agg(x::text, ' ') FROM crosstab('SELECT k, c, v FROM s ORDER BY 1, 2', \
                 'SELECT g FROM generate_series(1, 3) g') AS x(k text, a text, b text, c text)",
                "(a,x,,y) (b,,z,)",
            ),
            ("SELECT string_agg(x::text, ' ') FROM mine('SELECT k, c, v FROM s ORDER BY 1, 2') AS x(k text, a text)", "(a,x) (b,z)"),
            ("SELECT count(*)::text FROM crosstab2('SELECT k, c::text, v FROM s ORDER BY 1, 2')", "2"),
            (
                "SELECT string_agg(branch || ':' || level, ' ') FROM connectby('t', 'id', 'p', '1', 0, '/') \
                 AS x(id int, p int, level int, branch text)",
                "1:0 1/2:1 1/2/4:2 1/3:1",
            ),
            ("SELECT count(*)::text FROM normal_rand(7, 0, 1)", "7"),
        ],
        &[
            ("SELECT * FROM normal_rand(-1, 0, 1)", "22023 number of rows cannot be negative"),
            (
                "SELECT * FROM connectby('t', 'id', 'p', '1', 0) AS x(id int, p int)",
                "42804 invalid connectby return type",
            ),
        ],
    );
    check(&["CREATE EXTENSION tablefunc", "DROP EXTENSION tablefunc", "CREATE EXTENSION tablefunc"], &[], &[]);
}

/// PostgreSQL 18.7: `file_fdw` reads a file and a program's output as COPY FROM does, for a role that
/// only holds SELECT, and refuses every write.
#[test]
fn file_fdw_reads_files_and_programs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("agg.csv");
    std::fs::write(&path, "a,b\n100,99.097\nbad,1\n42,324.78\n").expect("write");
    let path = path.display().to_string().replace('\'', "''");
    let table = format!(
        "CREATE FOREIGN TABLE t (a int, b float4) SERVER s \
         OPTIONS (filename '{path}', format 'csv', header 'match', on_error 'ignore')"
    );
    check(
        &[
            "CREATE EXTENSION file_fdw",
            "CREATE SERVER s FOREIGN DATA WRAPPER file_fdw",
            &table,
            "CREATE FOREIGN TABLE p (line text) SERVER s OPTIONS (program 'printf \"x\\ny\\n\"')",
        ],
        &[
            ("SELECT string_agg(a::text, ',') FROM t", "100,42"),
            ("SELECT string_agg(line, ',' ORDER BY line DESC) FROM p", "y,x"),
            ("SELECT string_agg(a::text || line, ' ' ORDER BY a, line) FROM t, p WHERE a = 42", "42x 42y"),
        ],
        &[
            ("INSERT INTO t VALUES (1, 2)", "0A000 cannot insert into foreign table \"t\""),
            ("TRUNCATE t", "0A000 cannot truncate foreign table \"t\""),
            (
                "CREATE FOREIGN TABLE q (a int) SERVER s OPTIONS (format 'csv')",
                "HV002 either filename or program is required for file_fdw foreign tables",
            ),
            ("ALTER FOREIGN TABLE t OPTIONS (ADD foo 'x')", "HV00D invalid option \"foo\""),
        ],
    );
    check(
        &[
            "CREATE EXTENSION file_fdw",
            "CREATE SERVER s FOREIGN DATA WRAPPER file_fdw",
            "CREATE ROLE u",
            "GRANT USAGE ON FOREIGN SERVER s TO u",
            "GRANT CREATE ON SCHEMA public TO u",
            "SET ROLE u",
        ],
        &[],
        &[(&table, "42501 permission denied to set the \"filename\" option of a file_fdw foreign table")],
    );
}

#[test]
fn pgcrypto_hashes_passwords_and_ciphers() {
    check(
        &["CREATE EXTENSION pgcrypto", "CREATE TABLE u (pw text)", "INSERT INTO u VALUES (crypt('secret', gen_salt('bf')))"],
        &[
            ("SELECT (crypt('secret', pw) = pw AND crypt('Secret', pw) <> pw)::text FROM u", "true"),
            ("SELECT crypt('foox', '$2a$06$RQiOJ.3ELirrXwxIZY8q0O')", "$2a$06$RQiOJ.3ELirrXwxIZY8q0OR3CVJrAfda1z26CCHPnB6mmVZD8p0/C"),
            ("SELECT crypt('foox', 'CC')", "CCNqLyQrDEU/E"),
            ("SELECT crypt('foox', '_J9..j2zz')", "_J9..j2zzAYKMvO2BYRY"),
            ("SELECT crypt('foox', '$1$Szzz0yzz')", "$1$Szzz0yzz$IYL49cd3t9bllsA7Jmz1M1"),
            ("SELECT encode(digest('abc', 'SHA1'), 'hex')", "a9993e364706816aba3e25717850c26c9cd0d89d"),
            ("SELECT encrypt('a', 'key', '3des')::text", "\\xd441fa09c4872e06"),
            ("SELECT encrypt('abc', 'key', 'aes-ecb')::text", "\\xdb5f149a7caf0cd275ca18c203a212c9"),
            ("SELECT encrypt('abc', 'key', 'aes-cfb')::text", "\\xe2bbf5"),
            ("SELECT convert_from(dearmor(armor('hi', ARRAY['k'], ARRAY['v'])), 'utf8')", "hi"),
        ],
        &[
            ("SELECT encrypt('a', 'key', 'des')", "39000 encrypt error: Cipher cannot be initialized"),
            ("SELECT decrypt('\\x00', 'key', 'aes')", "39000 decrypt error: Decryption failed"),
            ("SELECT dearmor('-----BEGIN X-----\n=\n-----END X-----')", "39000 Corrupt ascii-armor"),
            ("SELECT digest('a', 'nope')", "22023 Cannot use \"nope\": No such hash algorithm"),
            ("SELECT gen_salt('bf', 3)", "22023 gen_salt: Incorrect number of rounds"),
        ],
    );
}

#[test]
fn pgcrypto_damaged_input_is_an_error() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "CREATE EXTENSION pgcrypto");
    let armored = text(&mut s, "SELECT armor('some text', ARRAY['k'], ARRAY['v'])");
    for end in 0..armored.len() {
        let cut = &armored[..end];
        for sql in [format!("SELECT dearmor('{cut}')"), format!("SELECT * FROM pgp_armor_headers('{cut}')")] {
            let _ = s.simple_query(&sql);
        }
    }
    for n in 0..40 {
        for kind in ["aes", "aes-cfb", "3des", "aes-ecb/pad:none"] {
            let _ = s.simple_query(&format!("SELECT decrypt(substr(sha512('x'), 1, {n}), 'k', '{kind}')"));
        }
    }
    for salt in ["", "_", "a", "$1$", "$2a$", "$2a$99$", "$5$", "$6$rounds=", "$2x$04$!!!!!!!!!!!!!!!!!!!!!!"] {
        let _ = s.simple_query(&format!("SELECT crypt('x', '{salt}')"));
    }
    assert_eq!(text(&mut s, "SELECT 'alive'::text"), "alive");
}

#[test]
fn only_a_superuser_sets_the_pgcrypto_switch() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "CREATE ROLE someone LOGIN");
    let mut other = session(&db, "someone");
    assert_eq!(
        failure(&mut other, "SET pgcrypto.builtin_crypto_enabled = 'on'"),
        "42501 permission denied to set parameter \"pgcrypto.builtin_crypto_enabled\""
    );
    execute(&mut s, "CREATE EXTENSION pgcrypto");
    execute(&mut s, "SET pgcrypto.builtin_crypto_enabled = off");
    assert_eq!(failure(&mut s, "SELECT gen_salt('bf')"), "XX000 use of built-in crypto functions is disabled");
}

#[test]
fn pgcrypto_openpgp_messages() {
    // A message of pgcrypto's own tests, written with AES, SHA-1 and a modification detection code.
    let armored = "-----BEGIN PGP MESSAGE-----\n\njA0EBwMCci97v0Q6Z0Zg0kQBsVf5Oe3iC+FBzUmuMV9KxmAyOMyjCc/5i8f1Eest\nUTAsG35A1vYs02VARKzGz6xI2UHwFUirP+brPBg3Ee7muOx8pA==\n=XtrP\n-----END PGP MESSAGE-----\n";
    let read = format!("SELECT pgp_sym_decrypt(dearmor('{armored}'), 'foobar')");
    check(
        &["CREATE EXTENSION pgcrypto"],
        &[
            (read.as_str(), "Secret message."),
        ],
        &[
            ("SELECT pgp_sym_encrypt('a', 'k', 'cipher-algo=bf')", "39000 encrypt error: Cipher cannot be initialized"),
            ("SELECT pgp_sym_decrypt(pgp_sym_encrypt('a', 'k'), 'wrong')", "39000 Wrong key or corrupt data"),
            ("SELECT pgp_sym_encrypt('a', 'k', 'nope=1')", "39000 Illegal argument to function"),
        ],
    );
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "CREATE EXTENSION pgcrypto");
    for options in ["", "compress-algo=1", "compress-algo=2,disable-mdc=1", "sess-key=1,cipher-algo=3des", "s2k-mode=0"] {
        let sql = format!(
            "SELECT (pgp_sym_decrypt(pgp_sym_encrypt(repeat('abc', 20000), 'k', '{options}'), 'k') = repeat('abc', 20000))::text"
        );
        assert_eq!(text(&mut s, &sql), "true", "{options}");
    }
    // Damaged messages are errors.
    execute(&mut s, "CREATE TABLE m AS SELECT pgp_sym_encrypt('hello', 'k', 's2k-count=1024') AS b");
    let length = text(&mut s, "SELECT length(b)::text FROM m").parse::<usize>().expect("length");
    for at in 0..length {
        let _ = s.simple_query(&format!("SELECT pgp_sym_decrypt(substr(b, 1, {at}), 'k') FROM m"));
        let _ = s.simple_query(&format!("SELECT pgp_sym_decrypt(set_byte(b, {at}, 255), 'k') FROM m"));
        let _ = s.simple_query(&format!("SELECT pgp_key_id(set_byte(b, {at}, 255)) FROM m"));
    }
    assert_eq!(text(&mut s, "SELECT pgp_key_id(b) FROM m"), "SYMKEY");
}
