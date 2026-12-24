//! Which statements share a query identifier; `=` and `!` are what PostgreSQL 18.7 answers for the pairs.

use crate::support::{rows, session};
use pgarbor::Database;

const PAIRS: [(&str, &str, char); 37] = [
    ("select a from t where c = 1", "select t.a from public.t where c = 2", '='),
    ("select a from t", "select a as z from t", '='),
    ("select a from t", "select c from t", '!'),
    ("select a from t", "select a from u", '!'),
    ("select a from t", "select a from s.t", '='),
    ("select a from t x", "select a from u x", '='),
    ("select a from t where c in (1,2,3)", "select a from t where c in (4,5)", '='),
    ("select a from t where c in (1)", "select a from t where c in (4,5)", '!'),
    ("select array[1,2]", "select array[3,4,5]", '='),
    ("select 1", "select 'a'", '!'),
    ("select 1", "select 2", '='),
    ("select 1", "select 1::bigint", '!'),
    ("select a from t order by a", "select a from t order by a desc", '!'),
    ("select a from t limit 1", "select a from t limit 5", '='),
    ("select a from t limit 1", "select a from t offset 1", '!'),
    ("select a from t where c = 1", "select a from t where c <> 1", '!'),
    ("select * from t", "select a,b,c from t", '='),
    ("select sum(c) over w from t window w as ()", "select sum(c) over v from t window v as ()", '='),
    ("with q as (select 1) select * from q", "with r as (select 1) select * from r", '!'),
    ("insert into t(a) values (1)", "insert into t(a) values (2)", '='),
    ("insert into t(a) values (1)", "insert into t(c) values (1)", '!'),
    ("update t set a = 1 where c = 2", "update t set a = 3 where c = 4", '='),
    ("delete from t", "delete from u", '!'),
    ("select a from t where c in (1, null)", "select a from t where c in (4,5,6)", '='),
    ("select a from t group by a", "select distinct a from t", '!'),
    ("select a from t union select a from u", "select a from t union all select a from u", '!'),
    ("select a from t for update", "select a from t for share", '!'),
    ("select a from t join u using (a)", "select a from t left join u using (a)", '!'),
    ("select a from t where c = any('{1,2}'::int[])", "select a from t where c in (1,2)", '!'),
    ("select -1", "select 5", '='),
    ("select a from t where exists (select 1 from u where u.a=t.a)", "select a from t where not exists (select 1 from u where u.a=t.a)", '!'),
    ("insert into t values (1) on conflict do nothing", "insert into t values (1)", '!'),
    ("insert into t values (1,'x',2),(3,'y',4)", "insert into t values (1,'x',2),(3,'y',4),(5,'z',6)", '!'),
    ("select a from t where (a,c) in ((1,2),(3,4))", "select a from t where (a,c) in ((1,2),(3,4),(5,6))", '!'),
    ("select a from t where b like 'x%'", "select a from t where b like 'yy%'", '='),
    ("select case when a>0 then 1 end from t", "select case when a>0 then 2 else 3 end from t", '='),
    ("select count(*) from t", "select count(a) from t", '!'),
];

#[test]
fn statements_share_a_query_identifier_as_in_postgresql() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(
        "create table t(a int,b text,c int); create table u(a int,b text,c int); create schema s;
         create table s.t(a int,b text,c int); set compute_query_id = on",
    )
    .expect("setup");
    let mut identify = |sql: &str| {
        let lines = format!("{:?}", rows(&mut s, &format!("explain (verbose, costs off) {sql}")));
        let (_, id) = lines.split_once("Query Identifier: ").expect("identifier shown");
        id.chars().take_while(|c| *c == '-' || c.is_ascii_digit()).collect::<String>()
    };
    for (a, b, same) in PAIRS {
        assert_eq!(identify(a) == identify(b), same == '=', "{a} / {b}");
    }
}
