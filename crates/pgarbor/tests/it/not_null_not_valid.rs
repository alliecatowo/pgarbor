//! PG 18 `NOT NULL ... NOT VALID` table constraints. Expected behaviour taken from PostgreSQL 18.

use crate::support::{execute, rows};
use pgarbor_types::Datum;

#[test]
fn not_valid_not_null_is_enforced_for_new_rows_until_validated() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE t (x int)");
    execute(&mut s, "INSERT INTO t VALUES (NULL)");
    execute(&mut s, "ALTER TABLE t ADD CONSTRAINT n NOT NULL x NOT VALID");
    let state = "SELECT convalidated FROM pg_constraint WHERE conname = 'n'";
    assert_eq!(rows(&mut s, state), vec![vec![Datum::Bool(false)]]);
    assert!(s.simple_query("INSERT INTO t VALUES (NULL)").is_err());
    assert!(s.simple_query("ALTER TABLE t ADD PRIMARY KEY (x)").is_err());
    assert!(s.simple_query("ALTER TABLE t VALIDATE CONSTRAINT n").is_err());
    execute(&mut s, "DELETE FROM t");
    execute(&mut s, "ALTER TABLE t ALTER x SET NOT NULL");
    assert_eq!(rows(&mut s, state), vec![vec![Datum::Bool(true)]]);
    execute(&mut s, "CREATE TABLE u (a int, NOT NULL a NOT VALID)");
}

#[test]
fn a_partitioned_table_answers_null_tests_from_its_own_constraint() {
    let (_db, mut s) = crate::support::open_main();
    for sql in [
        "create table ntp (a int, b int) partition by list (b)",
        "create table ntc partition of ntp for values in (1)",
        "insert into ntp values (null, 1), (2, 1)",
        "alter table ntc add constraint ntc_nn not null a not valid",
        "alter table ntp alter column a set not null",
    ] {
        crate::support::execute(&mut s, sql);
    }
    for (sql, rows) in [
        ("select count(*) from ntp where a is null", "0"),
        ("select count(*) from ntc where a is null", "1"),
        ("select count(*) from ntp where a is not null", "2"),
        ("select count(*) from (values (1)) v(x) left join ntp on ntp.b = v.x where ntp.a is null", "1"),
    ] {
        assert_eq!(crate::support::seen(&mut s, sql), rows, "{sql}");
    }
}

#[test]
fn on_conflict_reads_a_constant_array_to_prove_an_index_predicate() {
    let (_db, mut s) = crate::support::open_main();
    crate::support::execute(&mut s, "create table oca (a int, b int)");
    crate::support::execute(&mut s, "create unique index on oca (a) where b > 0");
    for predicate in ["b in (1, null)", "b = any('{1,2}')", "b = any('{}'::int[])"] {
        crate::support::execute(&mut s, &format!("insert into oca values (1, 1) on conflict (a) where {predicate} do nothing"));
    }
    assert_eq!(
        crate::support::seen(&mut s, "insert into oca values (1, 1) on conflict (a) where b in (1, -1) do nothing"),
        "42P10 there is no unique or exclusion constraint matching the ON CONFLICT specification"
    );
}

#[test]
fn a_duplicate_key_is_reported_before_a_null_in_a_table_not_rewritten() {
    let (_db, mut s) = crate::support::open_main();
    crate::support::execute(&mut s, "create table dup_null (a int, b int)");
    crate::support::execute(&mut s, "insert into dup_null values (null, 1), (1, 1), (1, 2)");
    for (sql, error) in [
        ("alter table dup_null add primary key (a)", "23505 could not create unique index \"dup_null_pkey\""),
        ("alter table dup_null add check (b > 1), add unique (a)", "23505 could not create unique index \"dup_null_a_key\""),
        ("alter table dup_null alter a type bigint, add primary key (a)", "23502 column \"a\" of relation \"dup_null\" contains null values"),
    ] {
        assert_eq!(crate::support::seen(&mut s, sql), error, "{sql}");
    }
}

#[test]
fn parent_not_null_when_child_has_not_valid_matches_pg18() {
    let (_db, mut s) = crate::support::open_main();
    let seen = |s: &mut pgarbor::Session, sql: &str| crate::support::seen(s, sql);

    // INHERITS: child has NOT VALID NOT NULL (with NULL rows).
    for sql in [
        "CREATE TABLE nn_par (a int)",
        "CREATE TABLE nn_ch () INHERITS (nn_par)",
        "INSERT INTO nn_ch VALUES (NULL)",
        "ALTER TABLE nn_ch ADD CONSTRAINT nn_ch_a NOT NULL a NOT VALID",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(
        seen(&mut s, "ALTER TABLE nn_par ADD CONSTRAINT nn_par_a NOT NULL a"),
        "55000 incompatible NOT VALID constraint \"nn_ch_a\" on relation \"nn_ch\""
    );
    assert_eq!(
        seen(&mut s, "ALTER TABLE nn_par ADD PRIMARY KEY (a)"),
        "55000 incompatible NOT VALID constraint \"nn_ch_a\" on relation \"nn_ch\""
    );
    execute(&mut s, "ALTER TABLE nn_par ALTER COLUMN a SET NOT NULL");
    assert_eq!(
        seen(&mut s, "SELECT conrelid::regclass::text, conname, convalidated, conislocal, coninhcount, connoinherit FROM pg_constraint WHERE contype = 'n' AND conrelid IN ('nn_par'::regclass, 'nn_ch'::regclass) ORDER BY 1, 2"),
        "nn_ch|nn_ch_a|f|t|Int2(1)|f; nn_par|nn_par_a_not_null|t|t|Int2(0)|f"
    );

    // INHERITS: child has NO INHERIT NOT NULL NOT VALID.
    for sql in [
        "CREATE TABLE nn_ni_par (a int)",
        "CREATE TABLE nn_ni_ch () INHERITS (nn_ni_par)",
        "INSERT INTO nn_ni_ch VALUES (NULL)",
        "ALTER TABLE nn_ni_ch ADD CONSTRAINT nn_ni_ch_a NOT NULL a NO INHERIT NOT VALID",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(
        seen(&mut s, "ALTER TABLE nn_ni_par ADD CONSTRAINT nn_ni_par_a NOT NULL a"),
        "55000 cannot change NO INHERIT status of NOT NULL constraint \"nn_ni_ch_a\" on relation \"nn_ni_ch\""
    );
    assert_eq!(
        seen(&mut s, "ALTER TABLE nn_ni_par ALTER COLUMN a SET NOT NULL"),
        "0A000 cannot change NO INHERIT status of NOT NULL constraint \"nn_ni_ch_a\" on relation \"nn_ni_ch\""
    );

    // INHERITS: child has NOT VALID with NO NULL rows -> ADD CONSTRAINT NOT NULL still fails with 55000.
    for sql in [
        "CREATE TABLE nn_empty_par (a int)",
        "CREATE TABLE nn_empty_ch () INHERITS (nn_empty_par)",
        "ALTER TABLE nn_empty_ch ADD CONSTRAINT nn_empty_ch_a NOT NULL a NOT VALID",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(
        seen(&mut s, "ALTER TABLE nn_empty_par ADD CONSTRAINT nn_empty_par_a NOT NULL a"),
        "55000 incompatible NOT VALID constraint \"nn_empty_ch_a\" on relation \"nn_empty_ch\""
    );

    // INHERITS: parent ADD CONSTRAINT ... NOT NULL NOT VALID succeeds and increments child's inhcount.
    execute(&mut s, "ALTER TABLE nn_empty_par ADD CONSTRAINT nn_empty_par_a NOT NULL a NOT VALID");
    assert_eq!(
        seen(&mut s, "SELECT conrelid::regclass::text, conname, convalidated, conislocal, coninhcount, connoinherit FROM pg_constraint WHERE contype = 'n' AND conrelid IN ('nn_empty_par'::regclass, 'nn_empty_ch'::regclass) ORDER BY 1, 2"),
        "nn_empty_ch|nn_empty_ch_a|f|t|Int2(1)|f; nn_empty_par|nn_empty_par_a|f|t|Int2(0)|f"
    );

    // PARTITION: child has NOT VALID with NULL rows.
    for sql in [
        "CREATE TABLE nn_pt (a int, b int) PARTITION BY LIST (b)",
        "CREATE TABLE nn_ptc PARTITION OF nn_pt FOR VALUES IN (1)",
        "INSERT INTO nn_ptc VALUES (NULL, 1)",
        "ALTER TABLE nn_ptc ADD CONSTRAINT nn_ptc_a NOT NULL a NOT VALID",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(
        seen(&mut s, "ALTER TABLE nn_pt ADD CONSTRAINT nn_pt_a NOT NULL a"),
        "55000 incompatible NOT VALID constraint \"nn_ptc_a\" on relation \"nn_ptc\""
    );
    execute(&mut s, "ALTER TABLE nn_pt ALTER COLUMN a SET NOT NULL");
    assert_eq!(
        seen(&mut s, "SELECT conrelid::regclass::text, conname, convalidated, conislocal, coninhcount, connoinherit FROM pg_constraint WHERE contype = 'n' AND conrelid IN ('nn_pt'::regclass, 'nn_ptc'::regclass) ORDER BY 1, 2"),
        "nn_pt|nn_pt_a_not_null|t|t|Int2(0)|f; nn_ptc|nn_ptc_a|f|t|Int2(1)|f"
    );

    // INHERITS: parent has NOT NULL NOT VALID and child has NOT NULL NOT VALID with NULL row;
    // parent SET NOT NULL validates both and fails with 23502 on the child.
    for sql in [
        "CREATE TABLE nn_v_par (a int)",
        "CREATE TABLE nn_v_ch () INHERITS (nn_v_par)",
        "INSERT INTO nn_v_ch VALUES (NULL)",
        "ALTER TABLE nn_v_ch ADD CONSTRAINT nn_v_ch_a NOT NULL a NOT VALID",
        "ALTER TABLE nn_v_par ADD CONSTRAINT nn_v_par_a NOT NULL a NOT VALID",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(
        seen(&mut s, "ALTER TABLE nn_v_par ALTER COLUMN a SET NOT NULL"),
        "23502 column \"a\" of relation \"nn_v_ch\" contains null values"
    );
}
