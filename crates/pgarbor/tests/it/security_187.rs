//! Security fixes of PostgreSQL 18.7. Every expected message is what the 18.7 server says.
use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

/// Each statement and what it shows.
fn check(s: &mut pgarbor::Session, cases: &[(&str, &str)]) {
    for (sql, expected) in cases {
        assert_eq!(seen(s, sql), *expected, "{sql}");
    }
}

/// Release note item 1: a composite type is not altered under a stored expression built on it.
#[test]
fn composite_type_is_not_altered_under_a_stored_expression() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE a AS (x int); CREATE TYPE b AS (x int); CREATE TYPE c AS (x int)");
    execute(&mut s, "CREATE FUNCTION d1(t text DEFAULT (row(1)::a)::text) RETURNS text LANGUAGE sql AS 'select t'");
    execute(&mut s, "CREATE VIEW v AS SELECT '(1)'::b AS c");
    execute(&mut s, "CREATE TABLE t7(d text, CHECK ((d::c) IS NOT NULL))");
    check(
        &mut s,
        &[
            ("ALTER TYPE a ALTER ATTRIBUTE x TYPE text", "0A000 cannot alter type \"a\" because function d1(text) uses it"),
            ("ALTER TYPE b ALTER ATTRIBUTE x TYPE text", "0A000 cannot alter type \"b\" because rule _RETURN on view v uses it"),
            (
                "ALTER TYPE c ALTER ATTRIBUTE x TYPE text",
                "0A000 cannot alter type \"c\" because constraint t7_d_check on table t7 uses it",
            ),
            ("ALTER TYPE b ADD ATTRIBUTE y int", ""),
        ],
    );
    // A view that reads the attribute of a value it builds is told about the type.
    execute(&mut s, "CREATE TYPE f AS (x int); CREATE VIEW vf AS SELECT (ROW(1)::f).x AS y");
    check(&mut s, &[("ALTER TYPE f ALTER ATTRIBUTE x TYPE bigint", "0A000 cannot alter type \"f\" because rule _RETURN on view vf uses it")]);
    // A check of a domain over the type does not use it by being there.
    execute(&mut s, "CREATE TYPE e AS (x int); CREATE DOMAIN de AS e CHECK (VALUE IS NOT NULL)");
    execute(&mut s, "CREATE TABLE tt(x int); CREATE DOMAIN dt AS tt CHECK (VALUE IS NOT NULL)");
    check(&mut s, &[("ALTER TYPE e ALTER ATTRIBUTE x TYPE bigint", ""), ("ALTER TABLE tt ALTER COLUMN x TYPE bigint", "")]);
}

/// A variable or a function's result gives a view no dependency on the row type, as in 18.7.
#[test]
fn a_view_of_whole_rows_does_not_block_its_table() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE a(i int, j varchar(10)); INSERT INTO a VALUES (1, 'x')");
    execute(&mut s, "CREATE VIEW va AS SELECT count(a.*) AS n FROM a; CREATE VIEW vj AS SELECT to_jsonb(a) AS d FROM a");
    execute(&mut s, "CREATE VIEW vr AS SELECT a AS r FROM a; CREATE MATERIALIZED VIEW m AS SELECT a::text AS d FROM a");
    check(
        &mut s,
        &[
            ("ALTER TABLE a ADD COLUMN k int DEFAULT 1", ""),
            ("ALTER TABLE a ALTER COLUMN j TYPE varchar(20)", ""),
            ("ALTER TABLE a RENAME TO b", ""),
        ],
    );
    check(&mut s, &[("SELECT n FROM va", "1"), ("SELECT r::text FROM vr", "(1,x,1)")]);
    // Columns of a function that returns a composite type are attributes of it.
    execute(&mut s, "CREATE TYPE t AS (i int, j int); CREATE FUNCTION f() RETURNS t LANGUAGE sql AS 'SELECT 1, 2'");
    execute(&mut s, "CREATE VIEW w AS SELECT * FROM f(); CREATE VIEW w1 AS SELECT (f()).i AS i");
    let used = "0A000 cannot alter type of a column used by a view or rule";
    check(&mut s, &[("ALTER TYPE t ALTER ATTRIBUTE j TYPE bigint", used)]);
}

/// CVE-2026-16237: `ON CONFLICT DO UPDATE` through a view does not touch a row the view hides.
#[test]
fn on_conflict_through_a_view_needs_a_visible_row() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE b(id int PRIMARY KEY, pub bool, note text)");
    execute(&mut s, "INSERT INTO b VALUES (1, true, 'x'), (2, false, 'hidden')");
    execute(&mut s, "CREATE VIEW v AS SELECT * FROM b WHERE pub");
    execute(&mut s, "CREATE VIEW outer_v WITH (security_barrier) AS SELECT * FROM v WHERE 1 / (length(note) - 6) < 9");
    let hidden = "55000 conflicting row is not visible through view \"v\"";
    check(
        &mut s,
        &[
            ("INSERT INTO v VALUES (2, true, 'n') ON CONFLICT (id) DO UPDATE SET note = 'changed'", hidden),
            ("INSERT INTO v VALUES (2, true, 'n') ON CONFLICT (id) DO UPDATE SET note = 'changed' WHERE false", hidden),
            // The inner view decides first: the outer one would divide by zero on this row.
            ("INSERT INTO outer_v VALUES (2, true, 'n') ON CONFLICT (id) DO UPDATE SET note = 'changed'", hidden),
            ("INSERT INTO v VALUES (2, true, 'n') ON CONFLICT DO NOTHING", ""),
            ("INSERT INTO v VALUES (1, true, 'n') ON CONFLICT (id) DO UPDATE SET note = 'y' RETURNING note", "y"),
            ("SELECT note FROM b ORDER BY id", "y; hidden"),
        ],
    );
}

/// CVE-2026-120154: the policies see the conflicting row before the statement's own WHERE does.
#[test]
fn on_conflict_checks_policies_before_the_where_clause() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE u; CREATE TABLE c(id int PRIMARY KEY, owner text, secret text)");
    execute(&mut s, "INSERT INTO c VALUES (2, 'other', 'hidden'); GRANT ALL ON c TO u");
    execute(&mut s, "ALTER TABLE c ENABLE ROW LEVEL SECURITY");
    execute(&mut s, "CREATE POLICY s ON c FOR SELECT USING (owner = current_user)");
    execute(&mut s, "CREATE POLICY w ON c FOR UPDATE USING (owner = current_user) WITH CHECK (true)");
    execute(&mut s, "CREATE POLICY i ON c FOR INSERT WITH CHECK (true); SET ROLE u");
    let refused = "42501 new row violates row-level security policy (USING expression) for table \"c\"";
    let insert = "INSERT INTO c VALUES (2, 'u', 'n') ON CONFLICT (id) DO UPDATE SET secret = 'x' WHERE";
    check(
        &mut s,
        &[(&format!("{insert} false"), refused), (&format!("{insert} 1 / (length(c.secret) - 6) > 0"), refused)],
    );
}

/// CVE-2026-116311: DROP OWNED leaves the policies of a table the caller does not own.
#[test]
fn drop_owned_leaves_policies_of_other_owners() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE eve; CREATE TABLE d(id int, owner name); INSERT INTO d VALUES (1, 'eve'), (2, 'bob')");
    execute(&mut s, "ALTER TABLE d ENABLE ROW LEVEL SECURITY; GRANT ALL ON d TO eve");
    execute(&mut s, "CREATE POLICY a ON d USING (true)");
    execute(&mut s, "CREATE POLICY only_own ON d AS RESTRICTIVE TO eve USING (owner = current_user)");
    execute(&mut s, "SET ROLE eve");
    let warnings = s.simple_query("DROP OWNED BY eve").expect("drop owned");
    let notices: Vec<String> = warnings.iter().flat_map(|o| o.notices.iter().map(|n| n.message.clone())).collect();
    assert!(notices.contains(&"role \"eve\" could not be removed from policy \"only_own\" for table \"d\"".to_string()), "{notices:?}");
    execute(&mut s, "RESET ROLE; GRANT ALL ON d TO eve; SET ROLE eve");
    check(&mut s, &[("SELECT count(*) FROM d", "1")]);
}

/// CVE-2026-116303: a foreign key check calls a cast function only if the owner of the table it reads may.
#[test]
fn foreign_key_checks_need_execute_on_the_cast_function() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE o; GRANT CREATE ON SCHEMA public TO PUBLIC; CREATE TYPE f AS ENUM ('1')");
    execute(&mut s, "CREATE FUNCTION f_int(f) RETURNS int LANGUAGE sql AS 'select $1::text::int'");
    execute(&mut s, "CREATE CAST (f AS int) WITH FUNCTION f_int(f) AS IMPLICIT; REVOKE EXECUTE ON FUNCTION f_int(f) FROM PUBLIC");
    execute(&mut s, "SET ROLE o; CREATE TABLE pk(i int PRIMARY KEY); INSERT INTO pk VALUES (1); RESET ROLE");
    execute(&mut s, "CREATE TABLE fk(v f REFERENCES pk)");
    check(
        &mut s,
        &[
            ("INSERT INTO fk VALUES ('1')", "42501 permission denied for function f_int"),
            ("ALTER TABLE pk OWNER TO postgres; ALTER TABLE fk OWNER TO o; GRANT INSERT ON fk TO o", ""),
            ("SET ROLE o; INSERT INTO fk VALUES ('1'); RESET ROLE; SELECT count(*) FROM fk", "1"),
        ],
    );
}

/// One query over both tables checks existing rows as the current user. Without the privilege to read
/// them, each row is checked as its trigger would, as the owner of the referenced table.
#[test]
fn validating_a_foreign_key_calls_casts_as_the_current_user() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE o; CREATE ROLE w; GRANT CREATE ON SCHEMA public TO PUBLIC; CREATE TYPE f AS ENUM ('1')");
    execute(&mut s, "CREATE FUNCTION f_int(f) RETURNS int LANGUAGE sql AS 'select $1::text::int'");
    execute(&mut s, "CREATE CAST (f AS int) WITH FUNCTION f_int(f) AS IMPLICIT; REVOKE EXECUTE ON FUNCTION f_int(f) FROM PUBLIC");
    execute(&mut s, "CREATE TABLE pk(i int PRIMARY KEY); INSERT INTO pk VALUES (1); ALTER TABLE pk OWNER TO o");
    execute(&mut s, "CREATE TABLE fk(v f); INSERT INTO fk VALUES ('1'); ALTER TABLE fk OWNER TO w");
    check(
        &mut s,
        &[
            ("ALTER TABLE fk ADD CONSTRAINT c FOREIGN KEY (v) REFERENCES pk", ""),
            ("ALTER TABLE fk DROP CONSTRAINT c", ""),
            ("GRANT EXECUTE ON FUNCTION f_int(f) TO w; GRANT REFERENCES, SELECT ON pk TO w", ""),
            ("SET ROLE w; ALTER TABLE fk ADD CONSTRAINT c FOREIGN KEY (v) REFERENCES pk; RESET ROLE", ""),
            ("ALTER TABLE fk DROP CONSTRAINT c; REVOKE SELECT ON pk FROM w", ""),
            ("SET ROLE w; ALTER TABLE fk ADD CONSTRAINT c FOREIGN KEY (v) REFERENCES pk", "42501 permission denied for function f_int"),
            ("RESET ROLE; GRANT EXECUTE ON FUNCTION f_int(f) TO o", ""),
            ("SET ROLE w; ALTER TABLE fk ADD CONSTRAINT c FOREIGN KEY (v) REFERENCES pk; RESET ROLE", ""),
        ],
    );
}

/// CVE-2026-116316: a security-restricted operation creates no temporary types either.
#[test]
fn security_restricted_operations_create_no_temporary_types() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE keep(i int); CREATE TABLE t(i int); INSERT INTO t VALUES (1)");
    let cases = [
        ("create type pg_temp.a as enum ()", "cannot create a type in a temporary schema"),
        ("create domain pg_temp.b as int", "cannot create a type in a temporary schema"),
        ("create type pg_temp.c as range (subtype = int)", "cannot create a type in a temporary schema"),
        ("create type pg_temp.d as (x int)", "cannot create temporary table"),
        ("create view pg_temp.v as select 1 as x", "cannot create temporary table"),
        ("create sequence pg_temp.s", "cannot create temporary table"),
        ("alter table pg_temp.keep add column n serial", "cannot create temporary table"),
    ];
    for (i, (ddl, message)) in cases.iter().enumerate() {
        execute(&mut s, &format!("CREATE FUNCTION f{i}(int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN EXECUTE '{ddl}'; RETURN $1; END $$"));
        let refused = format!("42501 {message} within security-restricted operation");
        check(&mut s, &[(&format!("CREATE MATERIALIZED VIEW m{i} AS SELECT f{i}(i) FROM t"), &refused)]);
    }
    // An index brings no type, and a shell type is allowed.
    execute(&mut s, "CREATE FUNCTION g(int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN CREATE INDEX ON pg_temp.keep(i); CREATE TYPE pg_temp.shell; RETURN $1; END $$");
    execute(&mut s, "CREATE MATERIALIZED VIEW m AS SELECT g(i) FROM t");
}

/// CVE-2026-120148: no extended statistics on anonymous records.
#[test]
fn statistics_refuse_transient_types() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE s(a int, b int)");
    check(
        &mut s,
        &[
            ("CREATE STATISTICS s1 ON (row(a, b)), a FROM s", "42P16 expression has pseudo-type record"),
            ("CREATE STATISTICS s2 ON (array[row(a, b)]), a FROM s", "42P16 expression has pseudo-type record[]"),
        ],
    );
}

/// CVE-2026-18447: no argument of a SQL function, in or out, is "any".
#[test]
fn sql_functions_have_no_pseudo_type_arguments() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let refused = "42P13 SQL functions cannot have arguments of type \"any\"";
    check(
        &mut s,
        &[
            ("CREATE FUNCTION a(OUT x \"any\", OUT y int) LANGUAGE sql AS 'select 1, 1'", refused),
            ("CREATE FUNCTION b(x int) RETURNS TABLE(y \"any\", z int) LANGUAGE sql AS 'select 1, 1'", refused),
            ("CREATE FUNCTION c(OUT x record, OUT y int) LANGUAGE sql AS 'select row(1), 1'", ""),
        ],
    );
}

/// CVE-2026-116335: commutators and negators return the type of their partner, and a shell is filled in by
/// the role that made it.
#[test]
fn operator_partners_return_one_type() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION f1(int, text) RETURNS bool LANGUAGE sql AS 'select true'");
    execute(&mut s, "CREATE FUNCTION f2(text, int) RETURNS int LANGUAGE sql AS 'select 1'");
    execute(&mut s, "CREATE OPERATOR === (LEFTARG = int, RIGHTARG = text, FUNCTION = f1)");
    check(
        &mut s,
        &[(
            "CREATE OPERATOR === (LEFTARG = text, RIGHTARG = int, FUNCTION = f2, COMMUTATOR = ===)",
            "42P13 commutator operator === does not return the same data type as operator ===",
        )],
    );
    // The partner named first is a shell; its type is checked when it is filled in.
    execute(&mut s, "CREATE OPERATOR <+> (LEFTARG = int, RIGHTARG = text, FUNCTION = f1, COMMUTATOR = <->)");
    check(
        &mut s,
        &[(
            "CREATE OPERATOR <-> (LEFTARG = text, RIGHTARG = int, FUNCTION = f2)",
            "42P13 commutator operator <+> does not return the same data type as operator <->",
        )],
    );
    // An operator that has its partner says so before its type is looked at.
    execute(&mut s, "CREATE FUNCTION fb(int, int) RETURNS bool LANGUAGE sql AS 'select true'");
    execute(&mut s, "CREATE FUNCTION fi(int, int) RETURNS int LANGUAGE sql AS 'select 1'");
    execute(&mut s, "CREATE OPERATOR ==== (LEFTARG = int, RIGHTARG = int, FUNCTION = fb)");
    execute(&mut s, "CREATE OPERATOR === (LEFTARG = int, RIGHTARG = int, FUNCTION = fb, COMMUTATOR = ====)");
    execute(&mut s, "CREATE OPERATOR @@@ (LEFTARG = int, RIGHTARG = int, FUNCTION = fi)");
    check(
        &mut s,
        &[(
            "ALTER OPERATOR @@@(int, int) SET (COMMUTATOR = ===)",
            "42P13 commutator operator === is already the commutator of operator ====",
        )],
    );
    execute(&mut s, "CREATE ROLE u; GRANT CREATE ON SCHEMA public TO u; SET ROLE u");
    execute(&mut s, "CREATE OPERATOR <*> (LEFTARG = int, RIGHTARG = text, FUNCTION = f1, COMMUTATOR = </>); RESET ROLE");
    check(
        &mut s,
        &[("CREATE OPERATOR </> (LEFTARG = text, RIGHTARG = int, FUNCTION = f2)", "42501 must be owner of operator </>")],
    );
}

/// CVE-2026-120143: a cursor over a transition table ends with its trigger function.
#[test]
fn cursors_over_transition_tables_end_with_the_trigger() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE m(i int)");
    execute(&mut s, "CREATE FUNCTION tg() RETURNS trigger LANGUAGE plpgsql AS $$ DECLARE c refcursor := 'kc'; BEGIN OPEN c FOR SELECT * FROM newt; RETURN NULL; END $$");
    execute(&mut s, "CREATE TRIGGER t AFTER INSERT ON m REFERENCING NEW TABLE AS newt FOR EACH STATEMENT EXECUTE FUNCTION tg()");
    execute(&mut s, "BEGIN; INSERT INTO m VALUES (1)");
    check(&mut s, &[("FETCH ALL FROM kc", "34000 cursor \"kc\" does not exist")]);
}

/// Release note item 37: a string past PostgreSQL's limit is its error, not an allocation of any size.
#[test]
fn built_strings_stop_at_the_limit() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "SELECT length(concat_ws(repeat(',', 100000), VARIADIC array_fill('x'::text, array[20000])))",
        "SELECT length(array_to_string(array_fill('x'::text, array[20000]), repeat(',', 100000)))",
        "SELECT length(string_agg('x', repeat(',', 100000))) FROM generate_series(1, 20000)",
        "SELECT length(regexp_replace(repeat('a', 20000), 'a', repeat('b', 100000), 'g'))",
        "SELECT length(format(repeat('%1$s', 20000), repeat('b', 100000)))",
        "SELECT length(replace(repeat('a', 2000000), 'a', repeat('b', 600)))",
        "SELECT length(regexp_replace(repeat('a', 2000000), '^.*$', repeat('\\&', 600)))",
    ] {
        let shown = seen(&mut s, sql);
        assert!(shown.starts_with("54000 string buffer exceeds maximum allowed length (1073741823 bytes)"), "{sql}: {shown}");
    }
}

/// CVE-2026-6467: no extension goes into a temporary schema.
#[test]
fn extensions_are_not_installed_in_temporary_schemas() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE tt(i int)");
    let shown = seen(&mut s, "DO $$ BEGIN EXECUTE format('CREATE EXTENSION citext SCHEMA %I', (SELECT nspname FROM pg_namespace WHERE oid = pg_my_temp_schema())); END $$");
    assert!(shown.starts_with("42939 unacceptable extension schema name \"pg_temp_"), "{shown}");
}

/// CVE-2026-116303: the casts of a referenced key run as the owner of the table that declares the foreign
/// key, not as the owner of one of its partitions.
#[test]
fn referential_actions_call_casts_as_the_owner_of_the_declaring_table() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE b; GRANT CREATE ON SCHEMA public TO b");
    execute(&mut s, "CREATE TABLE seen(f text, who text); GRANT ALL ON seen TO public");
    execute(&mut s, "SET ROLE b");
    execute(&mut s, "CREATE TYPE k AS (v int)");
    execute(
        &mut s,
        "CREATE FUNCTION k2t(k) RETURNS int LANGUAGE plpgsql AS \
         $$ begin insert into seen values ('k2t', current_user); return $1.v; end $$",
    );
    execute(
        &mut s,
        "CREATE FUNCTION t2k(int) RETURNS k LANGUAGE plpgsql AS \
         $$ begin insert into seen values ('t2k', current_user); return row($1)::k; end $$",
    );
    execute(&mut s, "CREATE CAST (k AS int) WITH FUNCTION k2t(k) AS IMPLICIT");
    execute(&mut s, "CREATE CAST (int AS k) WITH FUNCTION t2k(int) AS ASSIGNMENT");
    execute(&mut s, "CREATE TABLE pk(id int PRIMARY KEY); INSERT INTO pk VALUES (1), (2)");
    execute(&mut s, "CREATE TABLE f(x int, id k REFERENCES pk ON DELETE CASCADE ON UPDATE CASCADE) PARTITION BY LIST (x)");
    execute(&mut s, "CREATE TABLE f1 PARTITION OF f FOR VALUES IN (1); INSERT INTO f VALUES (1, row(1)::k)");
    execute(&mut s, "RESET ROLE; ALTER TABLE f1 OWNER TO postgres; DELETE FROM seen");
    execute(&mut s, "UPDATE pk SET id = 3 WHERE id = 1");
    execute(&mut s, "DELETE FROM pk WHERE id = 3");
    check(
        &mut s,
        &[("SELECT DISTINCT f, who FROM seen ORDER BY 1, 2", "k2t|b; t2k|b"), ("SELECT count(*) FROM f", "0")],
    );
}

/// `tableoid` of a row that a policy or a view checks is that of the partition that holds it.
#[test]
fn checks_see_the_tableoid_of_the_partition() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p(k int PRIMARY KEY, secret int) PARTITION BY RANGE (k)");
    execute(&mut s, "CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (0) TO (100); INSERT INTO p VALUES (1, 100)");
    execute(&mut s, "CREATE VIEW vp AS SELECT * FROM p WHERE tableoid = 'p'::regclass");
    execute(&mut s, "CREATE VIEW vp2 AS SELECT * FROM p WHERE tableoid = 'p2'::regclass");
    check(
        &mut s,
        &[
            (
                "INSERT INTO vp VALUES (1, 1) ON CONFLICT (k) DO UPDATE SET secret = 4 RETURNING *",
                "55000 conflicting row is not visible through view \"vp\"",
            ),
            ("INSERT INTO vp2 VALUES (1, 1) ON CONFLICT (k) DO UPDATE SET secret = 100 RETURNING *", "1|100"),
        ],
    );
    execute(&mut s, "CREATE ROLE u; GRANT ALL ON p TO u; ALTER TABLE p ENABLE ROW LEVEL SECURITY");
    execute(&mut s, "CREATE POLICY a ON p USING (tableoid = 'p'::regclass); SET ROLE u");
    let refused = "42501 new row violates row-level security policy for table \"p\"";
    check(
        &mut s,
        &[
            ("SELECT * FROM p", ""),
            ("INSERT INTO p VALUES (1, 1) ON CONFLICT (k) DO UPDATE SET secret = 1 / (p.secret - 100)", refused),
            ("INSERT INTO p VALUES (1, 1) ON CONFLICT (k) DO UPDATE SET secret = 3", refused),
            ("INSERT INTO p VALUES (2, 1)", refused),
        ],
    );
    execute(&mut s, "RESET ROLE; DROP POLICY a ON p; CREATE POLICY b ON p USING (tableoid = 'p2'::regclass); SET ROLE u");
    check(
        &mut s,
        &[
            ("INSERT INTO p VALUES (1, 1) ON CONFLICT (k) DO UPDATE SET secret = 7 RETURNING tableoid::regclass::text, *", "p2|1|7"),
            ("INSERT INTO p VALUES (3, 1) RETURNING tableoid::regclass::text, *", "p2|3|1"),
        ],
    );
}

/// A view condition may read the system columns of the conflicting row.
#[test]
fn on_conflict_through_a_view_over_system_columns() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(k int PRIMARY KEY, secret int)");
    execute(&mut s, "CREATE VIEW x AS SELECT * FROM t WHERE xmin::text <> '0'");
    execute(&mut s, "CREATE VIEW xn AS SELECT * FROM t WHERE tableoid <> 't'::regclass");
    execute(&mut s, "CREATE VIEW xw AS SELECT * FROM t WHERE t IS NOT NULL");
    let upsert = |view: &str, n: i32| {
        format!("INSERT INTO {view} VALUES (5, 1) ON CONFLICT (k) DO UPDATE SET secret = {n} RETURNING *")
    };
    check(
        &mut s,
        &[
            (&upsert("x", 0), "5|1"),
            (&upsert("x", 2), "5|2"),
            (&upsert("xn", 3), "55000 conflicting row is not visible through view \"xn\""),
            (&upsert("xw", 4), "5|4"),
        ],
    );
}

/// The cursors of the call end with it, not others that took one of their names, and no `DECLARE` reads
/// a transition table.
#[test]
fn a_trigger_ends_its_own_cursors_only() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE m(i int)");
    execute(&mut s, "CREATE FUNCTION mk() RETURNS void LANGUAGE plpgsql AS $$ DECLARE c refcursor := 'k3'; BEGIN OPEN c FOR SELECT 42; END $$");
    let body = |body: &str| format!("CREATE OR REPLACE FUNCTION tg() RETURNS trigger LANGUAGE plpgsql AS $$ {body} $$");
    execute(&mut s, &body("DECLARE c refcursor := 'k3'; BEGIN OPEN c FOR SELECT * FROM nt; CLOSE c; PERFORM mk(); RETURN NULL; END"));
    execute(&mut s, "CREATE TRIGGER t AFTER INSERT ON m REFERENCING NEW TABLE AS nt FOR EACH STATEMENT EXECUTE FUNCTION tg()");
    execute(&mut s, "BEGIN; INSERT INTO m VALUES (1)");
    check(&mut s, &[("FETCH ALL FROM k3", "42")]);
    execute(&mut s, "ROLLBACK");
    let refused = "XX000 executor could not find named tuplestore \"nt\"";
    for declare in ["DECLARE k2 CURSOR WITH HOLD FOR SELECT * FROM nt", "DECLARE k2 CURSOR FOR SELECT 1 WHERE EXISTS (SELECT FROM nt)"] {
        execute(&mut s, &body(&format!("BEGIN EXECUTE '{declare}'; RETURN NULL; END")));
        check(&mut s, &[("INSERT INTO m VALUES (1)", refused)]);
    }
    execute(&mut s, &body("BEGIN EXECUTE 'DECLARE k2 CURSOR FOR WITH nt AS (SELECT 7) SELECT * FROM nt'; RETURN NULL; END"));
    execute(&mut s, "BEGIN; INSERT INTO m VALUES (1)");
    check(&mut s, &[("FETCH ALL FROM k2", "7")]);
}

/// A field that a SQL-standard function body reads is not dropped from under it.
#[test]
fn a_function_body_depends_on_the_fields_it_reads() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE c7 AS (a int, b int); CREATE FUNCTION f7() RETURNS int LANGUAGE sql RETURN (ROW(1,2)::c7).a");
    execute(&mut s, "CREATE TABLE tt9(a int, b int); CREATE FUNCTION f9(x tt9) RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT (x).a; END");
    check(
        &mut s,
        &[
            (
                "ALTER TYPE c7 DROP ATTRIBUTE a",
                "2BP01 cannot drop column a of composite type c7 because other objects depend on it",
            ),
            (
                "ALTER TABLE tt9 DROP COLUMN a",
                "2BP01 cannot drop column a of table tt9 because other objects depend on it",
            ),
            ("ALTER TYPE c7 DROP ATTRIBUTE b", ""),
            ("ALTER TABLE tt9 DROP COLUMN b", ""),
        ],
    );
}

/// A string may not outgrow PostgreSQL's limit by the four bytes of its header.
#[test]
fn repeat_stops_at_the_size_limit_of_a_value() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    check(&mut s, &[("SELECT repeat('x', 1073741820)", "54000 requested length too large")]);
}

/// No extension goes into a temporary schema that the session has not used yet either.
#[test]
fn no_extension_in_a_temporary_schema_without_objects() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "SET search_path = pg_temp, public");
    let seen = seen(&mut s, "CREATE EXTENSION pg_trgm");
    assert!(seen.starts_with("42939 unacceptable extension schema name \"pg_temp_"), "{seen}");
}

/// The only output parameter of a function, of type record, is its result.
#[test]
fn a_single_out_record_is_the_result() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION o3(OUT r record) LANGUAGE sql AS $$ SELECT ROW(1,2) $$");
    execute(&mut s, "CREATE FUNCTION o20(OUT r record) LANGUAGE sql AS 'SELECT 1'");
    execute(&mut s, "CREATE FUNCTION o6(OUT r record) RETURNS SETOF record LANGUAGE sql AS $$ SELECT ROW(1,2) UNION ALL SELECT ROW(3,4) $$");
    check(
        &mut s,
        &[
            ("SELECT o3()::text", "(1,2)"),
            ("SELECT * FROM o3() AS z(p int, q int)", "1|2"),
            ("SELECT o20()::text", "(1)"),
            ("SELECT * FROM o20() AS z(p int)", "1"),
            ("SELECT o6()::text", "(1,2); (3,4)"),
            ("SELECT * FROM o6() AS z(p int, q int)", "1|2; 3|4"),
        ],
    );
}

/// A field or an element of an expression is an index element only inside parentheses of its own.
#[test]
fn an_index_element_takes_parentheses_around_a_field() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE r AS (a int, b int); CREATE TABLE t(a int, b int, c int[])");
    check(
        &mut s,
        &[
            ("CREATE INDEX ON t ((ROW(a, b)::r).a)", "42601 syntax error at or near \".\""),
            ("CREATE INDEX ON t ((c)[1])", "42601 syntax error at or near \"[\""),
            ("CREATE INDEX ON t (((ROW(a, b)::r).a), (c[1]), abs(a))", ""),
        ],
    );
}

/// A stored `ROW(...)` of a composite type keeps its meaning when the type's attributes change, in a
/// function body as in a view.
#[test]
fn a_stored_row_follows_the_attributes_of_its_type() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE c6 AS (a int, b int); CREATE TYPE c3 AS (a int, b int); CREATE TABLE tt(a int, b int)");
    execute(&mut s, "CREATE TYPE d AS (a int, b int)");
    for (ty, name) in [("c6", "6"), ("c3", "3"), ("tt", "t")] {
        execute(&mut s, &format!("CREATE FUNCTION f{name}() RETURNS int LANGUAGE sql RETURN (ROW(1,2)::{ty}).a"));
        execute(&mut s, &format!("CREATE VIEW v{name} AS SELECT (ROW(1,2)::{ty}).a"));
    }
    execute(&mut s, "CREATE FUNCTION g1() RETURNS d LANGUAGE sql BEGIN ATOMIC SELECT 1; SELECT ROW(1,2)::d; END");
    execute(&mut s, "CREATE FUNCTION g2() RETURNS d LANGUAGE sql RETURN ROW(1,2)::d");
    execute(&mut s, "ALTER TYPE c6 DROP ATTRIBUTE b; ALTER TYPE c3 ADD ATTRIBUTE c int; ALTER TABLE tt RENAME COLUMN a TO aa");
    execute(&mut s, "ALTER TYPE d DROP ATTRIBUTE a; ALTER TYPE d ADD ATTRIBUTE c int");
    check(
        &mut s,
        &[
            ("SELECT f6(), f3(), ft()", "1|1|1"),
            ("SELECT * FROM v6, v3, vt", "1|1|1"),
            ("SELECT g1()::text, g2()::text", "(2,)|(2,)"),
            ("SELECT pg_get_viewdef('v6')", " SELECT (ROW(1)::c6).a AS a;"),
            ("SELECT pg_get_viewdef('v3')", " SELECT (ROW(1, 2, NULL)::c3).a AS a;"),
        ],
    );
}

/// Renaming the type prints each stored text again, which must not lose what its `ROW(...)` meant.
#[test]
fn a_stored_row_printed_again_still_follows_its_type() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE c AS (a int, b int); CREATE VIEW v AS SELECT ROW(1,2)::c AS x");
    execute(&mut s, "CREATE FUNCTION f() RETURNS c LANGUAGE sql RETURN ROW(1,2)::c");
    execute(&mut s, "ALTER TYPE c ADD ATTRIBUTE d int; ALTER TYPE c RENAME TO c2; ALTER TYPE c2 ADD ATTRIBUTE e int");
    check(&mut s, &[("SELECT x::text, f()::text FROM v", "(1,2,,)|(1,2,,)")]);
    execute(&mut s, "ALTER TYPE c2 DROP ATTRIBUTE a; ALTER TYPE c2 RENAME TO c3; ALTER TYPE c3 ADD ATTRIBUTE g int");
    check(
        &mut s,
        &[("SELECT x::text, f()::text FROM v", "(2,,,)|(2,,,)"), ("SELECT pg_get_viewdef('v')", " SELECT ROW(2, NULL, NULL, NULL)::c3 AS x;")],
    );
}

/// The same for a default of an argument, a domain or a column.
#[test]
fn a_stored_row_default_follows_the_attributes_of_the_type() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE ct AS (a int, b text)");
    execute(&mut s, "CREATE FUNCTION g(x ct DEFAULT ROW(3,'z')::ct) RETURNS text LANGUAGE sql RETURN x::text");
    execute(&mut s, "CREATE DOMAIN dm AS ct DEFAULT ROW(5,'m')::ct; CREATE TABLE td(i int, c dm, j text DEFAULT (ROW(6,'n')::ct)::text)");
    execute(&mut s, "ALTER TYPE ct ADD ATTRIBUTE z int");
    check(&mut s, &[("SELECT g()", "(3,z,)"), ("INSERT INTO td(i) VALUES (1)", ""), ("SELECT c::text, j FROM td", "(5,m,)|(6,n,)")]);
    execute(&mut s, "ALTER TYPE ct DROP ATTRIBUTE b; ALTER TYPE ct RENAME TO ct2");
    check(&mut s, &[("SELECT g()", "(3,)"), ("INSERT INTO td(i) VALUES (2)", ""), ("SELECT c::text, j FROM td WHERE i = 2", "(5,)|(6,)")]);
}

/// A conflicting row is stored: its `ctid` is read from the row, not taken for that of a new one.
#[test]
fn on_conflict_reads_the_ctid_of_the_conflicting_row() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    check(
        &mut s,
        &[
            ("CREATE TABLE t(k int PRIMARY KEY, n int)", ""),
            ("INSERT INTO t VALUES (1,0)", ""),
            ("CREATE VIEW v_eq AS SELECT * FROM t WHERE ctid = '(0,1)'", ""),
            ("CREATE VIEW v_hide AS SELECT * FROM t WHERE ctid <> '(0,1)'", ""),
            ("CREATE VIEW v_gt AS SELECT * FROM t WHERE ctid > '(0,0)' AND ctid < '(100,0)'", ""),
            ("CREATE VIEW v_sub AS SELECT * FROM t WHERE EXISTS (SELECT 1 WHERE t.ctid < '(100,0)')", ""),
            ("CREATE VIEW v_chk AS SELECT * FROM t WHERE ctid < '(100,0)' WITH CHECK OPTION", ""),
            ("CREATE VIEW v_chku AS SELECT * FROM t WHERE ctid > '(100,0)' WITH CHECK OPTION", ""),
            ("INSERT INTO v_gt VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=1 RETURNING n", "1"),
            ("INSERT INTO v_sub VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=2 RETURNING n", "2"),
            ("INSERT INTO v_hide VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=3 RETURNING n", "3"),
            ("INSERT INTO v_chk VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=4 RETURNING n", "4"),
            ("INSERT INTO v_chk VALUES (2,1) ON CONFLICT (k) DO UPDATE SET n=5 RETURNING n", "1"),
            ("INSERT INTO v_chku VALUES (3,1) ON CONFLICT (k) DO UPDATE SET n=6 RETURNING n", "44000 new row violates check option for view \"v_chku\""),
            ("INSERT INTO v_chku VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=7 RETURNING n", "55000 conflicting row is not visible through view \"v_chku\""),
            ("TRUNCATE t; INSERT INTO t VALUES (1,0)", ""),
            ("INSERT INTO v_eq VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=8 RETURNING n", "8"),
            ("INSERT INTO v_eq VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=9 RETURNING n", "55000 conflicting row is not visible through view \"v_eq\""),
            ("INSERT INTO v_eq VALUES (4,1) RETURNING n", "1"),
            ("UPDATE v_chk SET n=10 WHERE k=1 RETURNING n", "10"),
            ("CREATE VIEW v_x AS SELECT * FROM t WHERE xmin::text <> '0' AND cmin::text <> '99' AND xmax::text <> '1' AND tableoid='t'::regclass WITH CHECK OPTION", ""),
            ("INSERT INTO v_x VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=11 RETURNING n", "11"),
            ("INSERT INTO v_x VALUES (6,1) RETURNING n", "1"),
            ("CREATE TABLE p(k int PRIMARY KEY, n int) PARTITION BY RANGE(k)", ""),
            ("CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)", ""),
            ("INSERT INTO p VALUES (1,0)", ""),
            ("CREATE VIEW vp AS SELECT * FROM p WHERE ctid < '(100,0)' AND tableoid='p1'::regclass", ""),
            ("CREATE VIEW vpc AS SELECT * FROM p WHERE ctid < '(100,0)' WITH CHECK OPTION", ""),
            ("INSERT INTO vp VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=12 RETURNING n", "12"),
            ("INSERT INTO vpc VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=13 RETURNING n", "13"),
            ("INSERT INTO vpc VALUES (2,1) ON CONFLICT (k) DO UPDATE SET n=14 RETURNING n", "1"),
            ("CREATE ROLE pr220_u", ""),
            ("CREATE TABLE r(k int PRIMARY KEY, n int)", ""),
            ("INSERT INTO r VALUES (1,0)", ""),
            ("ALTER TABLE r ENABLE ROW LEVEL SECURITY", ""),
            ("CREATE POLICY a ON r USING (ctid < '(100,0)' AND tableoid='r'::regclass) WITH CHECK (true)", ""),
            ("GRANT ALL ON r TO pr220_u", ""),
            ("SET ROLE pr220_u", ""),
            ("INSERT INTO r VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=15 RETURNING n", "42501 new row violates row-level security policy for table \"r\""),
            ("RESET ROLE", ""),
            ("ALTER POLICY a ON r USING (ctid > '(100,0)')", ""),
            ("SET ROLE pr220_u", ""),
            ("INSERT INTO r VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=16 RETURNING n", "42501 new row violates row-level security policy (USING expression) for table \"r\""),
            ("RESET ROLE", ""),
            ("ALTER POLICY a ON r USING (true) WITH CHECK (ctid > '(100,0)')", ""),
            ("SET ROLE pr220_u", ""),
            ("INSERT INTO r VALUES (7,1) ON CONFLICT (k) DO UPDATE SET n=17 RETURNING n", "1"),
            ("INSERT INTO r VALUES (1,1) ON CONFLICT (k) DO UPDATE SET n=18 RETURNING n", "18"),
            ("RESET ROLE", ""),
        ],
    );
}

/// Release note item 37 (the padding and quoting functions): the worst-case result of
/// `lpad`/`repeat`/`translate` plus its header must be a valid allocation, `4 * len + 4` for a
/// UTF-8 target. The 18.7 server says `54000 requested length too large` for each of these.
#[test]
fn padding_and_repeat_stop_at_the_limit() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    check(
        &mut s,
        &[
            ("SELECT length(lpad('x', 268435455, 'yz'))", "54000 requested length too large"),
            ("SELECT length(rpad('x', 268435455, 'yz'))", "54000 requested length too large"),
            ("SELECT length(repeat('ab', 536870912))", "54000 requested length too large"),
            ("SELECT length(repeat('ab', 536870910))", "54000 requested length too large"),
            ("SELECT length(translate(repeat('x', 268435455), 'x', 'y'))", "54000 requested length too large"),
        ],
    );
}

/// An argument default written as an uncast `ROW(...)` has a field for each attribute its type has now.
#[test]
fn a_row_argument_default_follows_the_attributes_of_its_type() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE t AS (a int, b int); CREATE TYPE u AS (a int, b int); CREATE DOMAIN du AS u");
    execute(&mut s, "CREATE FUNCTION f(x t DEFAULT row(4,5)) RETURNS text LANGUAGE sql AS 'select x::text'");
    execute(&mut s, "CREATE FUNCTION g(x du DEFAULT row(4,5)) RETURNS text LANGUAGE sql AS 'select x::text'");
    execute(&mut s, "CREATE TABLE tu(k int, x u DEFAULT row(4,5))");
    execute(&mut s, "ALTER TYPE t ADD ATTRIBUTE c int; ALTER TYPE u DROP ATTRIBUTE a, ADD ATTRIBUTE c text");
    check(
        &mut s,
        &[
            ("SELECT f()", "(4,5,)"),
            ("SELECT g()", "(5,)"),
            ("SELECT pg_get_function_arguments('f'::regproc)", "x t DEFAULT ROW(4, 5, NULL)"),
            ("SELECT pg_get_function_arguments('g'::regproc)", "x du DEFAULT ROW(5, NULL)"),
            ("SELECT pg_get_expr(proargdefaults, 0) FROM pg_proc WHERE proname = 'f'", "ROW(4, 5, NULL)"),
            ("SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 'tu'::regclass", "ROW(5, NULL)"),
        ],
    );
}

/// A range or shell type may be the first temporary object of a session, and the range type is refused to a
/// security-restricted operation like any other temporary type.
#[test]
fn a_range_or_shell_type_creates_the_temporary_schema() {
    let db = Database::in_memory().expect("create");
    for create in [
        "CREATE TYPE pg_temp.r AS RANGE (subtype = int4)",
        "CREATE TYPE pg_temp.sh",
        "CREATE TYPE public.r2 AS RANGE (subtype = int4, multirange_type_name = pg_temp.m2)",
    ] {
        check(&mut session(&db, "main"), &[(create, "")]);
    }
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE u; CREATE FUNCTION mk() RETURNS int LANGUAGE plpgsql AS 'begin execute ''CREATE TYPE pg_temp.r5 AS RANGE (subtype = int4)''; return 1; end'");
    execute(&mut s, "ALTER FUNCTION mk() OWNER TO u");
    check(
        &mut s,
        &[("CREATE MATERIALIZED VIEW mv AS SELECT mk()", "42501 cannot create a type in a temporary schema within security-restricted operation")],
    );
}

/// DROP OWNED revokes what the current user can revoke (PG runs REVOKE ALL for the role): a role does not
/// take away what others granted to it.
#[test]
fn drop_owned_revokes_as_the_current_user() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE u; CREATE ROLE v; CREATE TABLE p(k int); CREATE SCHEMA sc");
    execute(&mut s, "GRANT SELECT ON p TO u WITH GRANT OPTION; GRANT USAGE ON SCHEMA sc TO u");
    execute(&mut s, "SET ROLE u; GRANT SELECT ON p TO v; DROP OWNED BY u; RESET ROLE");
    let held = "SELECT has_table_privilege('u', 'p', 'select'), has_table_privilege('v', 'p', 'select'), has_schema_privilege('u', 'sc', 'usage')";
    check(&mut s, &[(held, "t|t|t")]);
    // The superuser acts as the owner, and what rested on the grant option goes too.
    execute(&mut s, "DROP OWNED BY u");
    check(&mut s, &[(held, "f|f|f")]);
}

/// The byte counts in the DETAIL are PostgreSQL's: a delimiter and its value are asked for in one piece
/// with a terminator, and `string_agg` counts the delimiter of its first row.
#[test]
fn joined_strings_report_the_sizes_postgresql_reports() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for (sql, len, more) in [
        ("SELECT length(concat_ws(repeat(',', 100000), VARIADIC array_fill('x'::text, array[20000])))", 1073710738, 100002),
        ("SELECT length(array_to_string(array_fill('x'::text, array[20000]), repeat(',', 100000)))", 1073710738, 100002),
        ("SELECT length(string_agg('x', repeat(',', 100000))) FROM generate_series(1, 20000)", 1073710737, 100000),
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        let detail = format!("Cannot enlarge string buffer containing {len} bytes by {more} more bytes.");
        assert_eq!(error.detail.as_deref(), Some(detail.as_str()), "{sql}");
    }
}

/// `record[]` does not become an array of a composite type: only an `ARRAY[..]` cast to one is taken apart.
#[test]
fn anonymous_record_arrays_are_not_converted_to_composite_arrays() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE n AS (p int, q int); CREATE TABLE t(x n[])");
    check(
        &mut s,
        &[
            (
                "CREATE FUNCTION a(x n[] DEFAULT array[row(1,2)]) RETURNS text LANGUAGE sql AS 'select 1'",
                "42804 argument of DEFAULT must be type n[], not type record[]",
            ),
            (
                "CREATE TABLE d(x n[] DEFAULT array[row(1,2)])",
                "42804 column \"x\" is of type n[] but default expression is of type record[]",
            ),
            ("INSERT INTO t VALUES (array[row(1,2)])", "42804 column \"x\" is of type n[] but expression is of type record[]"),
            ("SELECT ('{}'::record[])::n[]", "42846 cannot cast type record[] to n[]"),
            ("SELECT ((array[row(1,2)])::n[])::text", "{\"(1,2)\"}"),
        ],
    );
}
