//! Partition keys that use the whole row of the table (PG `ExecInitPartitionDispatchInfo`,
//! `FormPartitionKeyDatum`, `map_partition_varattnos`). Every expected value is PostgreSQL 18.7's.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn rows_are_routed_by_the_row_of_the_partitioned_table() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "create table wr(a int, b int) partition by range ((wr))");
    execute(&mut s, "create table wr1 partition of wr for values from ('(0,0)') to ('(10,0)')");
    execute(&mut s, "create table wr2(b int, a int)");
    execute(&mut s, "alter table wr attach partition wr2 for values from ('(10,0)') to ('(20,0)')");
    execute(&mut s, "create table wl(a int, b int) partition by list ((wl))");
    execute(&mut s, "create table wl1 partition of wl default");
    execute(&mut s, "insert into wr values (1,1), (11,2)");
    execute(&mut s, "insert into wl values (1,1)");
    execute(&mut s, "insert into wr1 values (2,2)");
    execute(&mut s, "insert into wr2(a,b) values (12,3)");
    execute(&mut s, "update wr set a = 13 where a = 1");
    execute(&mut s, "insert into wr values (2,3) on conflict do nothing");
    execute(&mut s, "merge into wr using (values (11,4)) v(a, b) on wr.a = v.a when matched then update set a = 3");
    assert_eq!(seen(&mut s, "select tableoid::regclass::text, a, b from wr order by a, b"), "wr1|2|2; wr1|2|3; wr1|3|2; wr2|12|3; wr2|13|1");
    assert_eq!(
        seen(&mut s, "insert into wr1 values (15,5)"),
        "23514 new row for relation \"wr1\" violates partition constraint"
    );
    assert_eq!(
        seen(&mut s, "select pg_get_partition_constraintdef('wr1'::regclass)"),
        "(((wr1.*)::wr IS DISTINCT FROM NULL) AND ((wr1.*)::wr >= '(0,0)'::wr) AND ((wr1.*)::wr < '(10,0)'::wr))"
    );
}

#[test]
fn a_whole_row_inside_a_key_expression_is_the_parent_row() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "create table n(a int, b int) partition by list ((n is null))");
    execute(&mut s, "create table nt(b int, a int)");
    execute(&mut s, "alter table n attach partition nt for values in (true)");
    execute(&mut s, "create table nf partition of n for values in (false)");
    execute(&mut s, "insert into n values (null,null), (1,null)");
    execute(&mut s, "insert into nt values (null,null)");
    assert_eq!(seen(&mut s, "select tableoid::regclass::text, count(*) from n group by 1 order by 1"), "nf|1; nt|2");
    assert_eq!(seen(&mut s, "select pg_get_partition_constraintdef('nt'::regclass)"), "((((nt.*)::n IS NULL) IS NOT NULL) AND (((nt.*)::n IS NULL) = true))");
}

#[test]
fn bounds_of_rows_follow_added_and_dropped_columns() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "create table wl(a int, b int, c int) partition by list ((wl))");
    execute(&mut s, "create table wl1 partition of wl for values in ('(1,2,3)', '(,,)', null)");
    execute(&mut s, "alter table wl drop column b");
    execute(&mut s, "alter table wl add column d text");
    assert_eq!(
        seen(&mut s, "select pg_get_expr(relpartbound, oid) from pg_class where relname = 'wl1'"),
        "FOR VALUES IN ('(1,3,)', '(,,)', NULL)"
    );
    execute(&mut s, "insert into wl values (1,3,null)");
    assert_eq!(seen(&mut s, "select tableoid::regclass::text from wl"), "wl1");
    assert_eq!(
        seen(&mut s, "alter table wl alter column a type bigint"),
        "0A000 cannot alter table \"wl\" because table wl uses its row type"
    );
}

#[test]
fn a_detached_partition_keeps_its_bound_as_a_check_constraint() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "create table wr(a int, b int) partition by range ((wr))");
    execute(&mut s, "create table wr1(b int, a int)");
    execute(&mut s, "alter table wr attach partition wr1 for values from ('(0,0)') to ('(10,0)')");
    execute(&mut s, "insert into wr values (1,null)");
    execute(&mut s, "alter table wr detach partition wr1 concurrently");
    execute(&mut s, "insert into wr1(a,b) values (2,null)");
    assert_eq!(
        seen(&mut s, "insert into wr1(a,b) values (20,null)"),
        "23514 new row for relation \"wr1\" violates check constraint \"wr1_check\""
    );
}

#[test]
fn a_null_test_of_a_row_key_prunes_as_in_postgresql() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "create table wl(a int, b int) partition by list ((wl))");
    execute(&mut s, "create table wl1 partition of wl for values in ('(,)')");
    execute(&mut s, "create table wl2 partition of wl for values in (null)");
    execute(&mut s, "insert into wl values (null,null)");
    // PostgreSQL looks only at the partition of NULL, although the row of nulls is in another one.
    assert_eq!(seen(&mut s, "select count(*) from wl where wl is null"), "0");
}

#[test]
fn the_whole_row_of_a_partition_is_read_as_a_row_of_the_table_queried() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "create table p(a int, b int) partition by list (a)");
    execute(&mut s, "create table p1(b int, a int)");
    execute(&mut s, "alter table p attach partition p1 for values in (1)");
    execute(&mut s, "create table p2 partition of p for values in (2) partition by list (b)");
    execute(&mut s, "create table p21(b int, a int)");
    execute(&mut s, "alter table p2 attach partition p21 for values in (3)");
    execute(&mut s, "insert into p values (1,2), (2,3)");
    assert_eq!(seen(&mut s, "select a, b from p where p = '(1,2)'::p"), "1|2");
    assert_eq!(seen(&mut s, "select a, b from p where p = '(2,3)'::p"), "2|3");
    assert_eq!(
        seen(&mut s, "explain (costs off) select * from p where p = '(2,3)'::p and a = 2"),
        "Seq Scan on p21 p;   Filter: (((p.*)::p = '(2,3)'::p) AND (a = 2))"
    );
}

#[test]
fn a_cast_of_a_converted_whole_row_reads_the_converted_row() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "create table t(a int, b text, c int) partition by list (a)");
    execute(&mut s, "create table t1(c int, b text, a int)");
    execute(&mut s, "alter table t attach partition t1 for values in (1, 2)");
    execute(&mut s, "insert into t values (1, 'x', 10)");
    assert_eq!(seen(&mut s, "select t::text from t where t::text = '(1,x,10)'"), "(1,x,10)");
    assert_eq!(seen(&mut s, "select a from t where t::text like '(1,%' and a = 1"), "1");
    assert_eq!(seen(&mut s, "update t set b = 'y' where t::text like '(1,%' returning b"), "y");
    execute(&mut s, "create table u(a int, b text)");
    execute(&mut s, "create table u1(b text, a int)");
    execute(&mut s, "alter table u1 inherit u");
    execute(&mut s, "insert into u1 values ('q', 1)");
    assert_eq!(seen(&mut s, "select a from u where u::text = '(1,q)'"), "1");
}

#[test]
fn whole_rows_convert_from_every_level_and_from_either_parent() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "create table q1(a int, b text)");
    execute(&mut s, "create table q2(b text, d int)");
    execute(&mut s, "create table ch(e int) inherits (q1, q2)");
    execute(&mut s, "create table gch() inherits (ch)");
    execute(&mut s, "insert into gch values (9, 'g', 10, 11)");
    assert_eq!(seen(&mut s, "select q1::text from q1"), "(9,g)");
    assert_eq!(seen(&mut s, "select q2::text from q2"), "(g,10)");
    assert_eq!(seen(&mut s, "select ch::text from ch"), "(9,g,10,11)");
}
