//! ALTER COLUMN TYPE and ALTER TYPE ... ALTER ATTRIBUTE against objects that read the column or the type, with
//! PostgreSQL 18.7's messages (`find_composite_type_dependencies`, `RememberAllDependentForRebuilding`,
//! `DefineDomain`, `transformPartitionBoundValue`).

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn partition_key_reading_a_field_of_the_column_is_an_internal_error() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "create table attbl(a numeric)");
    execute(&mut s, "create table atref(b text) partition by range ((('(1)'::attbl).a + length(b)))");
    assert_eq!(
        seen(&mut s, "alter table attbl alter column a type bigint"),
        "XX000 unexpected object depending on column: table atref"
    );
}

/// Where the column or the table stores nothing, the users of the row type are found first.
#[test]
fn users_of_the_row_type_are_named_first_where_nothing_is_stored() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for (table, row, error) in [
        ("a int generated always as (123)", "(1)", "0A000 cannot alter table \"attbl\" because table atref uses its row type"),
        ("a int generated always as (123) stored", "(1)", "XX000 unexpected object depending on column: table atref"),
        ("a int, k int) partition by list (k", "(1,1)", "0A000 cannot alter table \"attbl\" because table atref uses its row type"),
    ] {
        execute(&mut s, &format!("create table attbl({table})"));
        execute(&mut s, &format!("create table atref(b text) partition by range ((('{row}'::attbl).a + length(b)))"));
        assert_eq!(seen(&mut s, "alter table attbl alter column a type bigint"), error, "{table}");
        execute(&mut s, "drop table atref, attbl");
    }
}

#[test]
fn partition_key_yielding_the_composite_type_blocks_alter_attribute_cascade() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "create type atcomp as (a bytea)");
    execute(&mut s, "create function atfunc(int) returns atcomp immutable language plpgsql as $$ begin return row($1); end $$");
    execute(&mut s, "create table atref (c int) partition by list (atfunc(c))");
    assert_eq!(
        seen(&mut s, "alter type atcomp alter attribute a type text cascade"),
        "0A000 cannot alter type \"atcomp\" because table atref uses it"
    );
}

#[test]
fn statistics_expression_yielding_the_composite_type_blocks_alter_attribute_cascade() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "create type atcomp as (a int)");
    execute(&mut s, "create table atref (c int, d int)");
    execute(&mut s, "create function atfunc(int) returns atcomp immutable language plpgsql as $$ begin return row($1); end $$");
    execute(&mut s, "create statistics atstat (mcv) on atfunc(c), d from atref");
    assert_eq!(
        seen(&mut s, "alter type atcomp alter attribute a type text cascade"),
        "0A000 cannot alter type \"atcomp\" because statistics object atstat uses it"
    );
}

#[test]
fn domain_default_null_stores_no_default_and_does_not_block_alter_attribute() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "create type atcomp as (a int)");
    execute(&mut s, "create domain atdomain as atcomp default null");
    assert_eq!(seen(&mut s, "select pg_get_expr(typdefaultbin, 0) is null from pg_type where oid = 'atdomain'::regtype"), "t");
    assert_eq!(seen(&mut s, "alter type atcomp alter attribute a type text cascade"), "");
}

#[test]
fn whole_row_partition_key_reads_bounds_as_the_table_row_type() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "create table at_ptab2 (a int, b int) partition by range ((at_ptab2))");
    execute(&mut s, "create table at_ptab2_p partition of at_ptab2 for values from ('(0,0)') to ('(9,9)')");
    assert_eq!(
        seen(&mut s, "alter table at_ptab2 alter column a type bigint"),
        "0A000 cannot alter table \"at_ptab2\" because table at_ptab2 uses its row type"
    );
}

#[test]
fn adding_a_column_with_a_default_to_a_whole_row_partitioned_table_is_allowed() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "create table p(a int, b int) partition by range ((p))");
    execute(&mut s, "alter table p add column d int default 1");
    execute(&mut s, "alter table p add column f timestamptz default clock_timestamp()");
    assert_eq!(seen(&mut s, "alter table p alter column a type bigint"), "0A000 cannot alter table \"p\" because table p uses its row type");
}

#[test]
fn errors_of_alter_column_type_point_where_postgresql_points() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "create table ep (a int, b text) partition by list (b)");
    execute(&mut s, "create table ep1 partition of ep for values in ('x') partition by list (a)");
    let sql = "alter table ep alter column a type text";
    let error = s.simple_query(sql).err().expect(sql);
    assert_eq!(error.position, Some("alter table ep alter column ".len() as u32 + 1));
    execute(&mut s, "create table ec (id int)");
    let sql = "alter table ec alter column id type int collate \"C\"";
    let error = s.simple_query(sql).err().expect(sql);
    assert_eq!(error.position, Some("alter table ec alter column id type int ".len() as u32 + 1));
}
