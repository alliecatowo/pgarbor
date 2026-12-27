//! Wave 11 Lane 11H integration tests:
//! - `join:3342,3362`: outer-join reduction passes outer LEFT JOIN ON quals into the nullable side
//!   so nested `t4 LEFT JOIN t5` reduces to an INNER JOIN inside `NOT EXISTS`.
//! - `join:4345,4466`: nested LEFT JOINs reduce transitively to INNER JOINs under strict upper quals.
//! - `join:6631`: strict column inside `ANY` SubPlan testexpr (even alongside volatile `random()`)
//!   reduces LEFT JOIN to INNER JOIN.
//! - `join:10961`: composite foreign-key join selectivity (with const EC correction) produces
//!   PG 18.7's 100-row estimate and chooses Hash Join over Nested Loop + Index Scan.
//! - `join:11457`: `LEFT JOIN t2 ON t2.a = 1 WHERE t2.a IS NULL` reduces to Anti Join even when
//!   `t2.a = 1` has been pushed down into `t2`.
use crate::support::{execute, rows, session};
use pgarbor::{Database, OpenOptions, Session};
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

#[test]
fn outer_join_in_antijoin_reduces_nested_left_join_to_inner() {
    let db = Database::in_memory().expect("create db");
    let mut s = session(&db, "main");
    execute(&mut s, "create temp table tt4x(c1 int, c2 int, c3 int);");
    let plan = explain_text(
        &mut s,
        "explain (costs off)
         select * from tt4x t1
         where not exists (
           select 1 from tt4x t2
             left join tt4x t3 on t2.c3 = t3.c1
             left join ( select t5.c1 as c1
                         from tt4x t4 left join tt4x t5 on t4.c2 = t5.c1
                       ) a1 on t3.c2 = a1.c1
           where t1.c1 = t2.c2
         );",
    );
    assert!(
        plan.contains("Merge Join") && !plan.contains("Merge Left Join\n                     Merge Cond: (t4.c2 = t5.c1)"),
        "expected t4 LEFT JOIN t5 to reduce to INNER JOIN:\n{plan}"
    );
    assert!(plan.contains("Hash Anti Join"), "expected Hash Anti Join:\n{plan}");
    assert!(plan.contains("t4.c2 = t5.c1"), "expected t4.c2 = t5.c1 join condition:\n{plan}");
}

#[test]
fn any_subplan_with_volatile_sibling_reduces_left_join_to_inner() {
    let db = Database::in_memory().expect("create db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "create table onek (unique1 int, unique2 int);
         create table int8_tbl (q1 bigint, q2 bigint);
         insert into onek select g, g from generate_series(1, 100) g;
         insert into int8_tbl values (123, 456);
         analyze onek, int8_tbl;",
    );
    let plan = explain_text(
        &mut s,
        "explain (costs off)
         select a.unique1, b.unique2
         from onek a left join onek b on a.unique1 = b.unique2
         where (b.unique2, random() > 0) = any (select q1, random() > 0 from int8_tbl c where c.q1 < b.unique1);",
    );
    assert!(
        !plan.contains("Left Join") && !plan.contains("Right Join"),
        "expected LEFT JOIN to reduce to INNER JOIN via ANY SubPlan testexpr:\n{plan}"
    );
}

#[test]
fn left_join_reduces_to_anti_with_pushed_down_rhs_qual() {
    let db = Database::in_memory().expect("create db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "create temp table skip_fetch (a int, b int);
         insert into skip_fetch select i % 3, i from generate_series(0, 30) i;
         create index on skip_fetch(a);
         analyze skip_fetch;
         set enable_indexonlyscan = off;
         set enable_seqscan = off;",
    );
    let plan = explain_text(
        &mut s,
        "explain (costs off)
         select t1.a from skip_fetch t1 left join skip_fetch t2 on t2.a = 1 where t2.a is null;",
    );
    assert!(plan.contains("Anti Join"), "expected Anti Join:\n{plan}");
    assert!(!plan.contains("Filter: (t2.a IS NULL)"), "redundant IS NULL filter should be dropped:\n{plan}");
    let out = rows(
        &mut s,
        "select count(*) from skip_fetch t1 left join skip_fetch t2 on t2.a = 1 where t2.a is null;",
    );
    assert_eq!(out, vec![vec![Datum::Int8(0)]]);
}

#[test]
fn composite_fk_join_selectivity_chooses_hash_join() {
    let db = Database::in_memory().expect("create db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "create temp table fkest (x int, x10 int, x10b int, x100 int);
         insert into fkest select x, x/10, x/10, x/100 from generate_series(1, 1000) x;
         create unique index on fkest(x, x10, x100);
         analyze fkest;",
    );
    let before = explain_text(
        &mut s,
        "explain (costs off)
         select * from fkest f1
           join fkest f2 on (f1.x = f2.x and f1.x10 = f2.x10b and f1.x100 = f2.x100)
           join fkest f3 on f1.x = f3.x
         where f1.x100 = 2;",
    );
    assert!(before.contains("Nested Loop"), "without FK expected Nested Loop:\n{before}");

    execute(
        &mut s,
        "alter table fkest add constraint fk
           foreign key (x, x10b, x100) references fkest (x, x10, x100);",
    );
    let after = explain_text(
        &mut s,
        "explain (costs off)
         select * from fkest f1
           join fkest f2 on (f1.x = f2.x and f1.x10 = f2.x10b and f1.x100 = f2.x100)
           join fkest f3 on f1.x = f3.x
         where f1.x100 = 2;",
    );
    assert!(
        !after.contains("Nested Loop") && after.contains("Hash Join"),
        "with FK expected Hash Join:\n{after}"
    );
    let out = rows(
        &mut s,
        "select count(*) from fkest f1
           join fkest f2 on (f1.x = f2.x and f1.x10 = f2.x10b and f1.x100 = f2.x100)
           join fkest f3 on f1.x = f3.x
         where f1.x100 = 2;",
    );
    assert_eq!(out, vec![vec![Datum::Int8(100)]]);
}

#[test]
fn nested_left_joins_reduce_transitively_to_inner_joins() {
    let db = Database::in_memory().expect("create db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "create temp table onerow as select 1 as c;
         create temp table int4_tbl (f1 int);
         insert into int4_tbl values (0), (1);
         create temp table tenk1 (unique1 int, unique2 int, stringu1 text, stringu2 text);
         create unique index on tenk1(unique1);
         create unique index on tenk1(unique2);
         insert into tenk1 select g, g, 'a', 'b' from generate_series(0, 99) g;
         analyze onerow, int4_tbl, tenk1;",
    );
    let plan = explain_text(
        &mut s,
        "explain (costs off)
         select t1.unique2, t1.stringu1, t2.unique1, t2.stringu2 from
           tenk1 t1
           inner join int4_tbl i1
             left join (select v1.x2, v2.y1, 11 as d1
                        from (select 1, 0 from onerow) v1(x1, x2)
                        left join (select 3, 1 from onerow) v2(y1, y2)
                        on v1.x1 = v2.y2) subq1
             on (i1.f1 = subq1.x2)
           on (t1.unique2 = subq1.d1)
           left join tenk1 t2
           on (subq1.y1 = t2.unique1)
         where t1.unique2 < 42 and t1.stringu1 > t2.stringu2;",
    );
    assert!(!plan.contains("Left Join"), "expected all left joins to reduce to inner joins:\n{plan}");
}

#[test]
fn file_lock_reopen_roundtrip_smoke() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("db.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create db");
    let mut s = session(&db, "main");
    execute(&mut s, "create table t_fk_p (id int primary key); create table t_fk_c (id int references t_fk_p(id));");
    execute(&mut s, "insert into t_fk_p values (1); insert into t_fk_c values (1);");
    drop(s);
    db.close().expect("close db");
    drop(db);
    let db2 = Database::open(&path, OpenOptions::default()).expect("reopen db");
    let mut s2 = session(&db2, "main");
    let out = rows(
        &mut s2,
        "select count(*) from t_fk_c c left join t_fk_p p on c.id = p.id where p.id is null;",
    );
    assert_eq!(out, vec![vec![Datum::Int8(0)]]);
}
