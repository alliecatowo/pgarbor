use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn textsearch_builtin_dictionary_and_phrase_gap() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    assert_eq!(rows(&mut s, "SELECT to_tsvector('finnish'::regconfig,'kissa'::text)::text"), vec![vec![Datum::text("'kis':1")]]);
    assert_eq!(rows(&mut s, "SELECT ts_lexize('simple','')::text"), vec![vec![Datum::text("{}")]]);
    assert_eq!(rows(&mut s, "SELECT phraseto_tsquery('english','cat ' || repeat('the ',20000) || 'dog')::text"), vec![vec![Datum::text("'cat' <16382> 'dog'")]]);
}

#[test]
fn textsearch_snowball_languages_rust_stemmers_lacks() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for (config, text, vector) in [
        ("armenian", "տուն տներում գրքերի", "'գրքերի':3 'տներ':2 'տուն':1"),
        ("basque", "etxeetan", "'etxe':1"),
        ("irish", "bhfuinneoga", "'fuinneoga':1"),
    ] {
        let sql = format!("SELECT to_tsvector('{config}'::regconfig,'{text}'::text)::text");
        assert_eq!(rows(&mut s, &sql), vec![vec![Datum::text(vector)]], "{config}");
    }
}

#[test]
fn ts_rewrite_empty_query_and_inner_notice() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    assert_eq!(rows(&mut s, "SELECT ts_rewrite(''::tsquery,'SELECT x,y FROM nonexistent')::text"), vec![vec![Datum::text("")]]);
    let out = s.simple_query("SELECT ts_rewrite('a'::tsquery, $$SELECT ''::tsquery, 'b'::tsquery$$)").unwrap();
    assert!(out[0].notices.iter().any(|n| n.message.contains("text-search query doesn't contain lexemes")));
}

#[test]
fn ts_rewrite_stops_reading_rules_once_the_query_is_empty() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SEQUENCE read");
    // The row that empties the query is in the first or the second batch of 100 rows; PostgreSQL
    // reads one batch past it.
    for (emptied_at, read) in [(1, 200), (150, 300)] {
        execute(&mut s, "ALTER SEQUENCE read RESTART");
        let sql = format!("SELECT ts_rewrite('a'::tsquery, $$SELECT CASE g WHEN {emptied_at} THEN 'a'::tsquery ELSE 'z' END, CASE WHEN nextval('read') > 0 THEN ''::tsquery END FROM generate_series(1,1000) g$$)::text");
        assert_eq!(rows(&mut s, &sql), vec![vec![Datum::text("")]]);
        assert_eq!(rows(&mut s, "SELECT last_value FROM read"), vec![vec![Datum::Int8(read)]]);
    }
    let failing = |row: u32| format!("SELECT ts_rewrite('a'::tsquery, $$SELECT CASE g WHEN 1 THEN 'a'::tsquery ELSE 'z' END, CASE WHEN g = {row} THEN (1/(g-g))::text::tsquery ELSE '' END FROM generate_series(1,1000) g$$)::text");
    assert_eq!(rows(&mut s, &failing(201)), vec![vec![Datum::text("")]]);
    assert!(s.simple_query(&failing(200)).is_err());
}

#[test]
fn sql_rewrite_does_not_flatten_a_substitution_between_rules() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let sql = "SELECT numnode(ts_rewrite('a & x'::tsquery, $$SELECT a,b FROM (VALUES (1,'x'::tsquery,'b & c'::tsquery),(2,'a & b'::tsquery,'z'::tsquery)) v(i,a,b) ORDER BY i$$))";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Int4(5)]]);
}

#[test]
fn pg_column_size_distinguishes_expression_and_stored_varlena() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    assert_eq!(rows(&mut s, "SELECT pg_column_size('abc'::text), pg_column_size('abc'::bytea)"), vec![vec![Datum::Int4(7),Datum::Int4(7)]]);
    execute(&mut s, "CREATE TABLE t(v text,b bytea); INSERT INTO t VALUES('abc','abc')");
    assert_eq!(rows(&mut s, "SELECT pg_column_size(v), pg_column_size(b), pg_column_size(v || '') FROM t"), vec![vec![Datum::Int4(4),Datum::Int4(4),Datum::Int4(7)]]);
}

#[test]
fn headline_preserves_postgresql_fragment_end_behavior() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let sql = "SELECT ts_headline('simple','alpha beta+123','alpha & beta & ''+123'''::tsquery,'MaxFragments=1,MinWords=1,MaxWords=2')";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::text("<b>alpha</b> <b>beta</b><b>+123</b>")]]);
}

#[test]
fn headline_preserves_and_cover_inside_or_branch() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let sql = "SELECT ts_headline('simple','one two three four five six seven alpha beta','(alpha & beta) | gamma'::tsquery,'MaxFragments=1,MinWords=1,MaxWords=2')";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::text("<b>alpha</b> <b>beta</b>")]]);
    assert_eq!(rows(&mut s, "SELECT length(ts_headline('simple',repeat('x',2100),'x'::tsquery,'HighlightAll=true'))"), vec![vec![Datum::Int4(0)]]);
}

#[test]
fn textsearch_query_rejects_locking_select() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE docs(doc tsvector); INSERT INTO docs VALUES('word')");
    let err = s.simple_query("SELECT * FROM ts_stat('SELECT doc FROM docs FOR SHARE')").unwrap_err();
    assert_eq!(err.sqlstate.code(), "0A000");
    assert!(err.message.contains("SELECT FOR SHARE"), "{err:?}");
}

#[test]
fn deep_tsquery_trees_do_not_overflow_the_stack() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let int = |s: &mut _, sql: &str, n: i32| assert_eq!(rows(s, sql), vec![vec![Datum::Int4(n)]], "{sql}");
    int(&mut s, "SELECT numnode(to_tsquery('simple', repeat('(a) & ',1499)||'(a)'))", 2999);
    int(&mut s, "SELECT length(to_tsquery('simple', repeat('a & ',1000)||'a')::text)", 6003);
    int(&mut s, "SELECT numnode(phraseto_tsquery('simple', repeat('a ',2048)))", 4095);
    int(&mut s, "SELECT length(querytree((repeat('a & ',2047)||'a')::tsquery))", 12285);
    int(&mut s, "SELECT numnode((repeat('(',1023)||'a'||repeat(')',1023))::tsquery)", 1);
    // A tree of 1023 negations. Written without parentheses, PostgreSQL 18.6 and 18.7 both refuse it: only
    // 32 operators may wait in one pair of parentheses.
    int(&mut s, "SELECT numnode((repeat('!(',1023)||'a'||repeat(')',1023))::tsquery)", 1024);
    let error = s.simple_query("SELECT (repeat('!',1023)||'a')::tsquery").expect_err("too complex");
    assert_eq!(error.sqlstate.code(), "54000");
    int(&mut s, "SELECT numnode(ts_rewrite((repeat('a & ',2047)||'a')::tsquery, 'b'::tsquery, 'c'::tsquery))", 4095);
    assert_eq!(
        rows(&mut s, "SELECT ts_headline('simple','a b',(repeat('a & ',2047)||'a')::tsquery)"),
        vec![vec![Datum::text("<b>a</b>")]]
    );
    assert_eq!(
        rows(&mut s, "SELECT '!!(a|b)&!(!c <2> d)'::tsquery::text, (('((a)|(b))<->!((c))')::tsquery)::text"),
        vec![vec![Datum::text("!!( 'a' | 'b' ) & !( !'c' <2> 'd' )"), Datum::text("( 'a' | 'b' ) <-> !'c'")]]
    );
}

#[test]
fn ts_rewrite_output_order_and_matching_follow_postgresql() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let mut check = |call: &str, want: &str| {
        assert_eq!(rows(&mut s, &format!("SELECT {call}::text")), vec![vec![Datum::text(want)]], "{call}");
    };
    // Every expected value is PostgreSQL 18.6 output.
    let from = |query: &str, rules: &str| {
        format!("ts_rewrite('{query}', $$SELECT t::tsquery, s::tsquery FROM (VALUES {rules}) v(i,t,s) ORDER BY i$$)")
    };
    // Rules read from a query leave a canonical tree; the three-argument form keeps the shape.
    check(&from("a & x", "(1,'x','b & c')"), "'b' & 'c' & 'a'");
    check("ts_rewrite('a & x','x','b & c')", "'a' & 'b' & 'c'");
    check("ts_rewrite('a & b & c & d & e','z','w')", "'e' & 'c' & 'b' & 'a' & 'd'");
    check("ts_rewrite('a | b | c | d | e','e | a','x & y')", "'c' | 'b' | 'd' | 'y' & 'x'");
    check("ts_rewrite('a & b & c','a & c','z')", "'b' & 'z'");
    // An operator does not see lexemes substituted below it, a set already holding them does.
    check(&from("a & x", "(1,'x','b & c'),(2,'a & b','z')"), "'b' & 'c' & 'a'");
    check(&from("a & x & (b | q)", "(1,'x','b'),(2,'a & b','z')"), "'z' & ( 'b' | 'q' )");
    check(&from("!x", "(1,'x','b'),(2,'!b','z')"), "!'b'");
    check(&from("a & b & c", "(1,'c',''),(2,'a & b','z')"), "'b' & 'a'");
}

#[test]
fn headline_merges_or_matches_instead_of_expanding_them() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let many = "SELECT ts_headline('simple','x alpha y beta z',array_to_string(array_fill('(alpha | beta)'::text,ARRAY[13]),' & ')::tsquery)";
    assert_eq!(rows(&mut s, many), vec![vec![Datum::text("<b>alpha</b> y <b>beta</b>")]]);
    let doc = "'alpha one two three four five six beta c d e f g h i j k l m gamma','(alpha & beta) | gamma'";
    let sql = format!("SELECT ts_headline('simple',{doc},'MaxWords=5,MinWords=2')");
    assert_eq!(rows(&mut s, &sql), vec![vec![Datum::text("j k l m <b>gamma</b>")]]);
    let sql = format!("SELECT ts_headline('simple',{doc},'MaxFragments=3,MaxWords=5,MinWords=2')");
    let expected = "<b>alpha</b> one two three four ... five six <b>beta</b> ... <b>gamma</b>";
    assert_eq!(rows(&mut s, &sql), vec![vec![Datum::text(expected)]]);
}

#[test]
fn headline_positions_the_lexemes_of_a_thesaurus_replacement() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEXT SEARCH DICTIONARY th (template=thesaurus, dictfile=thesaurus_sample, dictionary=simple)");
    execute(&mut s, "CREATE TEXT SEARCH CONFIGURATION c (copy=simple)");
    execute(&mut s, "ALTER TEXT SEARCH CONFIGURATION c ALTER MAPPING FOR asciiword WITH th, simple");
    // PostgreSQL 18.6 answers: "booking tickets" is replaced by "order invitation cards".
    let marked = "<b>booking</b><b> </b><b>tickets</b>";
    for (query, expected) in [
        ("order <-> invitation", "<b> </b><b>tickets</b>".to_string()),
        ("cards <-> eta", format!("{marked} <b>eta</b>")),
        ("order <-> invitation <-> eta", marked.to_string()),
        ("invitation <-> cards", "zz".to_string()),
    ] {
        let sql = format!(
            "SELECT ts_headline('c', 'zz zeta booking tickets eta yy', '{query}'::tsquery, 'MaxWords=3, MinWords=1')"
        );
        assert_eq!(rows(&mut s, &sql), vec![vec![Datum::text(&expected)]], "{query}");
    }
}
