//! Statements nested as deeply as PostgreSQL 18.6 accepts them (`max_stack_depth` = 2MB). Results and
//! limits are the ones its server gives; depths are below the limits where an unoptimized build is slow.
//! Tests run on threads with 2MB of stack, less than one of
//! these statements needs, so running out of stack anywhere aborts the whole test process.

use crate::support;

use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// `open` `n` times, `inner`, `close` `n` times.
fn nest(open: &str, inner: &str, close: &str, n: usize) -> String {
    format!("{}{inner}{}", open.repeat(n), close.repeat(n))
}

fn value(s: &mut Session, sql: &str) -> Datum {
    match s.simple_query(sql) {
        Ok(out) => out[0].result.rows()[0][0].clone(),
        Err(e) => panic!("{:.60}...: {} {:.200}", sql, String::from_utf8_lossy(&e.sqlstate.0), e.message),
    }
}

fn error(s: &mut Session, sql: &str) -> (String, String) {
    match s.simple_query(sql) {
        Ok(_) => panic!("{sql:.60}... succeeded"),
        Err(e) => (String::from_utf8_lossy(&e.sqlstate.0).into_owned(), e.message.clone()),
    }
}

fn too_deep() -> (String, String) {
    ("54001".into(), "stack depth limit exceeded".into())
}

#[test]
fn long_operator_chains() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let plus = |n: usize| format!("select 1{}", "+1".repeat(n));
    assert_eq!(value(&mut s, &plus(2000)), Datum::Int4(2001));
    assert_eq!(value(&mut s, &plus(4000)), Datum::Int4(4001));
    assert_eq!(error(&mut s, &plus(5000)), too_deep());
    assert_eq!(error(&mut s, &plus(100_000)), too_deep());
    assert_eq!(value(&mut s, &format!("select length('a'{})", "||'a'".repeat(4000))), Datum::Int4(4001));
    // PG's grammar makes one list of an AND or OR chain, so its length does not matter.
    assert_eq!(value(&mut s, &format!("select false{}", " or false".repeat(20_000))), Datum::Bool(false));
    assert_eq!(value(&mut s, &format!("select true{} and null", " and true".repeat(20_000))), Datum::Null);
    let mixed = " and true or false".repeat(5_000);
    assert_eq!(value(&mut s, &format!("select true{mixed}")), Datum::Bool(true));
    let filter = " or oid = 1".repeat(10_000);
    assert_eq!(value(&mut s, &format!("select count(*) from pg_am where false{filter}")), Datum::Int8(0));
    // A syntax error behind a long chain drops the tree the parser has built so far.
    let (state, message) = error(&mut s, &format!("select 1{} )", "+1".repeat(100_000)));
    assert_eq!((state.as_str(), message.as_str()), ("42601", "syntax error at or near \")\""));
}

fn check_nested_expr(open: &str, inner: &str, close: &str, n: usize, expected: Datum) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    assert_eq!(value(&mut s, &format!("select {}", nest(open, inner, close, n))), expected, "{open}{close}");
    assert_eq!(error(&mut s, &format!("select {}", nest(open, inner, close, 30_000))), too_deep(), "{open}{close}");
}

#[test]
fn nested_expressions_parens() { check_nested_expr("(", "1", ")", 9_000, Datum::Int4(1)); }

#[test]
fn nested_expressions_add() { check_nested_expr("(1+", "1", ")", 3_000, Datum::Int4(3_001)); }

#[test]
fn nested_expressions_abs() { check_nested_expr("abs(", "1", ")", 2_000, Datum::Int4(1)); }

#[test]
fn nested_expressions_coalesce() { check_nested_expr("coalesce(", "1", ")", 2_000, Datum::Int4(1)); }

#[test]
fn nested_expressions_greatest() { check_nested_expr("greatest(1,", "1", ")", 1_000, Datum::Int4(1)); }

#[test]
fn nested_expressions_case() { check_nested_expr("case when true then ", "1", " end", 1_000, Datum::Int4(1)); }

#[test]
fn nested_expressions_not() { check_nested_expr("not ", "true", "", 3_000, Datum::Bool(true)); }

#[test]
fn nested_expressions_neg() { check_nested_expr("- ", "1", "", 4_500, Datum::Int4(1)); }

#[test]
fn nested_expressions_cast() { check_nested_expr("", "1", "::int8::int4", 1_000, Datum::Int4(1)); }

#[test]
fn nested_expressions_is_true() { check_nested_expr("", "true", " is true", 3_000, Datum::Bool(true)); }

#[test]
fn nested_expressions_xml() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let xml = nest("xmlconcat(", "'<a/>'", ")", 1_500);
    assert_eq!(value(&mut s, &format!("select {xml}::text")), Datum::Text("<a/>".into()));
    // What finds the operands of these is quadratic in the nesting, so it stops before PG does.
    let search = |n: usize| nest("xmlexists('a' passing xmlparse(content cast(", "true", " as text)))", n);
    assert_eq!(error(&mut s, &format!("select {}", search(70))).0, "2200M");
    assert_eq!(error(&mut s, &format!("select {}", search(3_000))), too_deep());
}

#[test]
fn nested_queries() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for (sql, expected) in [
        (format!("select {}", nest("(select ", "1", ")", 1_000)), Datum::Int4(1)),
        (format!("select * from {}", nest("(select * from ", "(select 1) x", ") x", 1_600)), Datum::Int4(1)),
        (format!("select {}", nest("exists(select ", "1", ")", 600)), Datum::Bool(true)),
        (nest("with x as (", "select 1", ") select * from x", 1_500), Datum::Int4(1)),
        (format!("select count(*) from (select 1{}) s", " union all select 1".repeat(1_500)), Datum::Int8(1_501)),
    ] {
        assert_eq!(value(&mut s, &sql), expected, "{sql:.40}");
    }
    let joins: String = (1..=1_000).map(|i| format!(" cross join (select 1 a) t{i}")).collect();
    assert_eq!(value(&mut s, &format!("select count(*) from (select 1 a) t0{joins}")), Datum::Int8(1));
    for sql in [
        format!("select {}", nest("(select ", "1", ")", 9_000)),
        format!("select * from {}", nest("(select * from ", "(select 1) x", ") x", 9_000)),
        format!("select 1{}", " union all select 1".repeat(20_000)),
    ] {
        assert_eq!(error(&mut s, &sql), too_deep(), "{sql:.40}");
    }
}

/// Definitions are stored as text, with parentheses around every operator, and parsed at each use.
/// Text nested more than 50 levels deep used to be stored, but could not be parsed again.
#[test]
fn stored_definitions_can_be_read_back() {
    let deep = |n: usize| nest("(", "a", "+1)", n);
    for n in [60, 600] {
        let e = deep(n);
        let sum = i32::try_from(n).expect("small") + 1;
        let dir = tempfile::tempdir().expect("directory");
        let path = dir.path().join("deep.arbor");
        let open = || Database::open_or_create(&path, OpenOptions::default()).expect("open");
        {
            let db = open();
            let mut s = session(&db, "main");
            for sql in [
                format!("create table d(a int check ({e} > 0), dflt int default {}, gen int generated always as ({e}) stored)", nest("abs(", "1", ")", n)),
                format!("create index on d (({e}))"),
                format!("create index on d (a) where {e} > 0"),
                format!("create view v as select {e} as x from d"),
                format!("create view long_or as select a from d where a = 1{}", " or a = 2".repeat(5 * n)),
                "create table log(a int)".to_string(),
                format!("create rule r as on insert to d do also insert into log values (new.{})", &deep(n)[n..]).replace("new.a", &format!("{}new.a", "(".repeat(n))),
                "create function tf() returns trigger language plpgsql as $$begin new.a := new.a; return new; end$$".to_string(),
                format!("create trigger t before insert on d for each row when ({} > 0) execute function tf()", deep(n).replace('a', "new.a")),
                format!("create function sql_text(a int) returns int language sql as $$select {e}$$"),
                format!("create function sql_body(a int) returns int language sql return {e}"),
                format!("create function pl(a int) returns int language plpgsql as $$begin return {e}; end$$"),
                "create role reader".to_string(),
                "grant select on d to reader".to_string(),
                "alter table d enable row level security".to_string(),
                format!("create policy p on d using ({e} > 0)"),
            ] {
                execute(&mut s, &sql);
            }
        }
        // A new process would find only what the file has.
        let db = open();
        let mut s = session(&db, "main");
        execute(&mut s, "insert into d(a) values (1)");
        assert_eq!(rows(&mut s, "select a, dflt, gen from d"), [[Datum::Int4(1), Datum::Int4(1), Datum::Int4(sum)]]);
        assert_eq!(error(&mut s, "insert into d(a) values (-2000000)").0, "23514");
        for sql in ["select x from v", "select a from log", "select sql_text(1)", "select sql_body(1)", "select pl(1)"] {
            assert_eq!(value(&mut s, sql), Datum::Int4(sum), "{n}: {sql}");
        }
        assert_eq!(value(&mut s, "select a from long_or"), Datum::Int4(1));
        // A rename rewrites the stored text.
        execute(&mut s, "drop rule r on d");
        execute(&mut s, "alter table d rename column a to b");
        assert_eq!(value(&mut s, "select x from v"), Datum::Int4(sum));
        execute(&mut s, "set role reader");
        assert_eq!(value(&mut s, "select b from d"), Datum::Int4(1));
    }
}

/// What could not be read back is refused when it is created.
#[test]
fn unreadable_definitions_are_refused() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for n in [3_000, 6_000] {
        let e = nest("not ", "true", "", n);
        match s.simple_query(&format!("create view v as select {e} as x")) {
            Ok(_) => {
                assert_eq!(value(&mut s, "select x from v"), Datum::Bool(true), "{n}");
                execute(&mut s, "drop view v");
            }
            Err(e) => assert_eq!((String::from_utf8_lossy(&e.sqlstate.0).into_owned(), e.message.clone()), too_deep()),
        }
    }
}

#[test]
fn recursive_routines() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "create function pl(a int) returns int language plpgsql as $$begin if a = 0 then return 0; end if; return pl(a-1)+1; end$$",
        "set check_function_bodies = off",
        "create function sq(a int) returns int language sql as $$select case when a = 0 then 0 else sq(a-1)+1 end$$",
        "create procedure pr(a int) language plpgsql as $$begin if a > 0 then call pr(a-1); end if; end$$",
        "create table d(a int)",
        "create function tf() returns trigger language plpgsql as $$begin if new.a > 0 then insert into d values (new.a-1); end if; return new; end$$",
        "create trigger t before insert on d for each row execute function tf()",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(value(&mut s, "select pl(700)"), Datum::Int4(700));
    assert_eq!(value(&mut s, "select sq(3000)"), Datum::Int4(3000));
    execute(&mut s, "call pr(400)");
    execute(&mut s, "insert into d values (400)");
    assert_eq!(value(&mut s, "select count(*) from d"), Datum::Int8(401));
    for sql in ["select pl(1000000)", "select sq(1000000)", "call pr(1000000)", "insert into d values (1000000)"] {
        assert_eq!(error(&mut s, sql), too_deep(), "{sql}");
    }
    // The depth is counted per call in progress, so an error leaves nothing behind.
    assert_eq!(value(&mut s, "select pl(700)"), Datum::Int4(700));

    let blocks = |n: usize| nest("begin ", "a := a+1;", " end;", n);
    execute(&mut s, &format!("create function nested(a int) returns int language plpgsql as $$begin {} return a; end$$", blocks(1_500)));
    assert_eq!(value(&mut s, "select nested(1)"), Datum::Int4(2));
    assert_eq!(error(&mut s, &format!("do $$declare a int; begin {} end$$", blocks(200_000))), too_deep());
}

#[test]
fn chains_of_views() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "create view v0 as select 1 as a");
    for i in 1..=120 {
        execute(&mut s, &format!("create view v{i} as select a+1 as a from v{}", i - 1));
    }
    assert_eq!(value(&mut s, "select a from v120"), Datum::Int4(121));
}

#[test]
fn nested_patterns() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    assert_eq!(value(&mut s, &format!("select 'a' ~ '{}'", nest("(", "a", ")", 6_000))), Datum::Bool(true));
    assert_eq!(
        error(&mut s, &format!("select 'a' ~ '{}'", nest("(", "a", ")", 1_000_000))),
        ("2201B".into(), "invalid regular expression: regular expression is too complex".into())
    );
    let phrase = format!("a{}", " <-> a".repeat(2_046));
    assert_eq!(value(&mut s, &format!("select numnode(ts_rewrite('{phrase}'::tsquery, 'b', 'c'))")), Datum::Int4(4_093));
}

/// Prepared statements keep their plans until the session ends, on whatever thread that is.
#[test]
fn prepared_statements_are_dropped_on_a_small_stack() {
    let db = Database::in_memory().expect("create");
    std::thread::Builder::new()
        .stack_size(512 << 10)
        .spawn(move || {
            let mut s = session(&db, "main");
            let deep = nest("abs(", "$1::int", ")", 2_000);
            s.prepare("p", &format!("select {deep}"), &[]).expect("prepare");
            let result = s.execute_prepared("p", &[Datum::Int4(-3)]).expect("execute");
            assert_eq!(result.rows(), [[Datum::Int4(3)]]);
            s.parse("q", &format!("select {deep}"), &[]).expect("parse");
            s.sync().expect("sync");
        })
        .expect("thread")
        .join()
        .expect("no error");
}
