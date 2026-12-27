//! Wave 10 Lane 10h integration tests:
//! - `merge:1000,1013`: Hash Full Join unmatched inner rows follow PG bucket order
//!   (`3,4,2,1` for analyzed small table at 1024 buckets; `3,4,1,2` for unanalyzed 4096 buckets).
//! - `equivclass:525`: user-defined alias hash operator uses Hash Full Join and executes cleanly.
//! - `join:6163,6217,6990,7020`: Memoize cache keys stay enabled on NULL placeholders and
//!   tighten `ndistinct` by base-relation row estimates while still skipping non-NULL constants
//!   (`join:4768`).
use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn explain_text(s: &mut Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .filter_map(|r| match r.into_iter().next() {
            Some(Datum::Text(line)) => Some(line),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn setup_equivclass_aliases(s: &mut Session) {
    execute(
        s,
        "create type int8alias1;
         create function int8alias1in(cstring) returns int8alias1
           strict immutable language internal as 'int8in';
         create function int8alias1out(int8alias1) returns cstring
           strict immutable language internal as 'int8out';
         create type int8alias1 (
             input = int8alias1in,
             output = int8alias1out,
             like = int8
         );
         create cast (int8 as int8alias1) without function;
         create cast (int8alias1 as int8) without function;
         create function int8alias1eq(int8, int8alias1) returns bool
           strict immutable language internal as 'int8eq';
         create operator = (
             procedure = int8alias1eq,
             leftarg = int8, rightarg = int8alias1,
             restrict = eqsel, join = eqjoinsel,
             merges, hashes
         );
         alter operator family integer_ops using hash add
           operator 1 = (int8, int8alias1);
         create function hashint8alias1(int8alias1) returns int
           strict immutable language internal as 'hashint8';
         alter operator family integer_ops using hash add
           function 1 hashint8alias1(int8alias1);",
    );
}

#[test]
fn full_join_unmatched_rows_follow_pg_bucket_order() {
    let db = Database::in_memory().expect("create db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "create table target (tid int, balance int);
         create table source (sid int, delta int);
         insert into target values (1, 10), (2, 20), (3, 30);
         insert into source values (3, 20), (4, 40);
         set enable_mergejoin = off;
         set enable_nestloop = off;",
    );
    // Unanalyzed default estimate selects 4096 buckets: hash(1)&4095=1862 < hash(2)&4095=3318.
    let unanalyzed = rows(
        &mut s,
        "select s.sid, t.tid from source s full join target t on s.sid = t.tid",
    );
    assert_eq!(
        unanalyzed,
        vec![
            vec![Datum::Int4(3), Datum::Int4(3)],
            vec![Datum::Int4(4), Datum::Null],
            vec![Datum::Null, Datum::Int4(1)],
            vec![Datum::Null, Datum::Int4(2)],
        ]
    );

    // Keep source's analyzed reltuples=3 (matching merge.out:983 `DELETE FROM SOURCE WHERE sid = 2`)
    // so target stays on the inner Hash build side with 1024 buckets:
    // hash(2)&1023=246 < hash(1)&1023=838.
    execute(
        &mut s,
        "insert into source values (2, 15);
         analyze target;
         analyze source;
         delete from source where sid = 2;",
    );
    let analyzed = rows(
        &mut s,
        "select s.sid, t.tid from source s full join target t on s.sid = t.tid",
    );
    assert_eq!(
        analyzed,
        vec![
            vec![Datum::Int4(3), Datum::Int4(3)],
            vec![Datum::Int4(4), Datum::Null],
            vec![Datum::Null, Datum::Int4(2)],
            vec![Datum::Null, Datum::Int4(1)],
        ]
    );
}

#[test]
fn equivclass_user_alias_hash_full_join_plans_and_executes() {
    let db = Database::in_memory().expect("create db");
    let mut s = session(&db, "main");
    setup_equivclass_aliases(&mut s);
    execute(
        &mut s,
        "create table tbl_nocom (a int8, b int8alias1);
         insert into tbl_nocom values (1, '2'::int8alias1), (2, '3'::int8alias1);
         set enable_hashjoin = on;
         set enable_mergejoin = off;",
    );
    let plan = explain_text(
        &mut s,
        "explain (costs off) select t1.b, t2.a from tbl_nocom t1 full join tbl_nocom t2 on t2.a = t1.b",
    );
    assert!(plan.contains("Hash Full Join"), "expected Hash Full Join:\n{plan}");
    let out = rows(
        &mut s,
        "select t1.b::int8, t2.a from tbl_nocom t1 full join tbl_nocom t2 on t2.a = t1.b order by 1 nulls last, 2 nulls last",
    );
    assert_eq!(
        out,
        vec![
            vec![Datum::Int8(2), Datum::Int8(2)],
            vec![Datum::Int8(3), Datum::Null],
            vec![Datum::Null, Datum::Int8(1)],
        ]
    );
}

#[test]
fn memoize_keeps_null_placeholders_and_tightens_filtered_base_rel_ndistinct() {
    let db = Database::in_memory().expect("create db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "create table int4_tbl (f1 int4);
         insert into int4_tbl values (0), (123456), (-123456), (2147483647), (-2147483647);
         create table int8_tbl (q1 int8, q2 int8);
         insert into int8_tbl values (123, 456), (123, 4567890123456789), (4567890123456789, 123), (4567890123456789, 4567890123456789), (4567890123456789, -4567890123456789);
         create table text_tbl (f1 text);
         insert into text_tbl values ('doh!'), ('hi de ho neighbor');
         create table a (id int primary key);
         create table onerow (id int);
         insert into onerow values (1);
         analyze int4_tbl, int8_tbl, text_tbl, a, onerow;",
    );

    // join:6163 — inner Limit subquery over i8.q1, t2.f1 keeps Memoize on both cache keys.
    let p6163 = explain_text(
        &mut s,
        "explain (verbose, costs off)
         select * from
           text_tbl t1
           left join int8_tbl i8
           on i8.q2 = 123,
           lateral (select i8.q1, t2.f1 from text_tbl t2 limit 1) as ss1,
           lateral (select ss1.* from text_tbl t3 limit 1) as ss2
         where t1.f1 = ss2.f1",
    );
    assert!(p6163.contains("Cache Key: (i8.q1), t2.f1"), "expected Memoize cache key in join:6163:\n{p6163}");

    // join:6990 — NULL::integer placeholder stays a Memoize cache key.
    let p6990 = explain_text(
        &mut s,
        "explain (verbose, costs off)
         select c1, c2
         from (select case when false then remov.id end as c1
               from int4_tbl i41 left join a remov on i41.f1 = remov.id) ss1
              right join int4_tbl i42 on false,
              lateral (select ss1.c1 as c2 from int4_tbl i43 offset 0) ss2",
    );
    assert!(p6990.contains("Memoize"), "expected Memoize in join:6990:\n{p6990}");
    assert!(p6990.contains("Cache Key: (NULL::integer)"), "expected NULL cache key in join:6990:\n{p6990}");

    // join:7020 — UNION ALL lateral with NULL::integer placeholder.
    let p7020 = explain_text(
        &mut s,
        "explain (verbose, costs off)
         select c1, c2
         from (select case when false then remov.id end as c1
               from int4_tbl i41 left join a remov on i41.f1 = remov.id) ss1
              right join int4_tbl i42 on false,
              lateral ((select ss1.c1 as c2 from int4_tbl i43 offset 0)
                       union all
                       (select ss1.c1 from int4_tbl i44 offset 0)) ss2",
    );
    assert!(p7020.contains("Memoize"), "expected Memoize in join:7020:\n{p7020}");
    assert!(p7020.contains("Cache Key: (NULL::integer)"), "expected NULL cache key in join:7020:\n{p7020}");

    // join:6217 — filtered nullable tt4.f1 caps ndistinct at 1 < calls (2).
    let p6217 = explain_text(
        &mut s,
        "explain (verbose, costs off)
         select 1 from
           text_tbl as tt1
           inner join text_tbl as tt2 on (tt1.f1 = 'foo')
           left join text_tbl as tt3 on (tt3.f1 = 'foo')
           left join text_tbl as tt4 on (tt3.f1 = tt4.f1),
           lateral (select tt4.f1 as c0 from text_tbl as tt5 limit 1) as ss1
         where tt1.f1 = ss1.c0",
    );
    assert!(p6217.contains("Memoize"), "expected Memoize in join:6217:\n{p6217}");
    assert!(p6217.contains("Cache Key: tt4.f1"), "expected tt4.f1 cache key in join:6217:\n{p6217}");

    // join:4768 — non-NULL constant placeholder `(1)` must NOT become a Memoize cache key.
    let p4768 = explain_text(
        &mut s,
        "explain (verbose, costs off)
         select v.k, g from (select 1) d
           left join (select t1.f1, 1 from int4_tbl t1, onerow t2
                        left join onerow t3 on true) s(x, y) on true
           left join lateral (select s.y from onerow t4) v(k) on true,
           lateral generate_series(v.k, 1) g
         where v.k > s.x",
    );
    assert!(!p4768.contains("Memoize"), "unexpected Memoize in join:4768:\n{p4768}");
}
