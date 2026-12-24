//! Views over a view whose INSTEAD OF triggers or `DO INSTEAD` rules carry out the changes. The conditions of plain
//! views restrict the rows that UPDATE, DELETE and MERGE reach; PostgreSQL 18.7 loses those of `security_barrier`
//! views, and so do we (contracts/amendments/security-barrier-over-trigger-view.md). Values from 18.7.

use crate::support::{execute, seen, session};
use pgarbor::{Database, Session};

/// The rows that `sql` reached, as the triggers and rules wrote them down.
fn reached(s: &mut Session, sql: &str) -> String {
    execute(s, "delete from log");
    execute(s, sql);
    seen(s, "select string_agg(a::text, ',' order by a) from log")
}

#[test]
fn triggers_get_the_rows_that_plain_views_leave() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "create table t(a int, b text)",
        "insert into t values (1, 'x'), (2, 'x'), (3, 'x'), (20, 'x')",
        "create table log(a int)",
        "create view low as select * from t where a < 10",
        "create function trg() returns trigger language plpgsql as $$ begin insert into log values (old.a); \
         if tg_op = 'DELETE' then return old; end if; return new; end $$",
        "create trigger tr instead of update or delete on low for each row execute function trg()",
        "create view plain as select * from low where a < 3",
        "create view barrier with (security_barrier) as select * from low where a < 3",
        "create view plain_over_barrier as select * from barrier where a > 1",
        "create view barrier_over_plain with (security_barrier) as select * from plain where a > 1",
    ] {
        execute(&mut s, sql);
    }
    for (view, rows) in [("plain", "1,2"), ("barrier", "1,2,3"), ("plain_over_barrier", "2,3"), ("barrier_over_plain", "1,2")] {
        for sql in [
            format!("update {view} set b = 'y'"),
            format!("delete from {view}"),
            format!("merge into {view} v using (values (1), (2), (3), (20)) w(k) on a = k when matched then update set b = 'm'"),
            format!("merge into {view} v using (values (99)) w(k) on a = k when not matched by source then delete"),
        ] {
            assert_eq!(reached(&mut s, &sql), rows, "{sql}");
        }
    }
}

#[test]
fn rules_of_a_table_keep_the_condition_of_a_barrier_view_and_those_of_a_view_do_not() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "create table n(a int)",
        "insert into n values (1), (2), (20)",
        "create table log(a int)",
        "create table ruled(a int)",
        "insert into ruled values (1), (2), (20)",
        "create rule ru as on update to ruled do instead insert into log values (old.a)",
        "create view over_table with (security_barrier) as select * from ruled where a < 10",
        "create view low as select * from n",
        "create rule lu as on update to low do instead insert into log values (old.a)",
        "create rule ld as on delete to low do instead insert into log values (old.a)",
        "create view over_view with (security_barrier) as select * from low where a < 10",
        "create view plain as select * from over_view where a > 1",
    ] {
        execute(&mut s, sql);
    }
    for (sql, rows) in [
        ("update over_table set a = a", "1,2"),
        ("update over_view set a = a", "1,2,20"),
        ("update over_view set a = a where a <> 1", "2,20"),
        ("delete from over_view", "1,2,20"),
        ("update plain set a = a", "2,20"),
    ] {
        assert_eq!(reached(&mut s, sql), rows, "{sql}");
    }
}
