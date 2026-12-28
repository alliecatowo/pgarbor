use crate::support;
use support::*;

/// The object kinds that `pgarbor dump` writes beyond tables: a collation with a column that names
/// it, a comment on a table and a column, and a row-level security policy. The expected lines are
/// the ones PostgreSQL 18.6 accepts when it reloads the dump.
#[test]
fn dump_writes_collations_comments_and_policies_for_a_reload() {
    let c=Cli::new(); c.init();
    json_ok(c.sql("main","CREATE COLLATION c1 (provider = libc, locale = 'C'); CREATE TABLE t(id int, v text COLLATE c1); COMMENT ON TABLE t IS 'hi'; COMMENT ON COLUMN t.v IS 'val'; ALTER TABLE t ENABLE ROW LEVEL SECURITY; CREATE POLICY p ON t FOR INSERT WITH CHECK (id > 0)"));
    let dump=c.dir.path().join("dump.sql");
    ok(c.run(&["dump",path(&c.db),"--output",path(&dump)]));
    let text=std::fs::read_to_string(&dump).unwrap();
    for line in [
        "CREATE COLLATION public.c1 (provider = libc, locale = 'C');",
        "CREATE TABLE public.t (id integer, v text COLLATE public.c1);",
        "ALTER TABLE public.t ENABLE ROW LEVEL SECURITY;",
        "CREATE POLICY p ON public.t FOR INSERT WITH CHECK ((id > 0));",
        "COMMENT ON TABLE public.t IS 'hi';",
        "COMMENT ON COLUMN public.t.v IS 'val';",
    ] {
        assert!(text.contains(line), "missing `{line}` in:\n{text}");
    }
}

/// Dumps what `setup` makes, loads the dump into a new file, and asks both the same questions.
fn reloads_alike(setup: &str, questions: &[&str]) {
    reloads_alike_into("SELECT 1",setup,questions)
}

/// `globals` runs on both files first: a dump does not create roles.
fn reloads_alike_into(globals: &str, setup: &str, questions: &[&str]) {
    let c=Cli::new(); c.init();
    json_ok(c.sql("main",globals));
    json_ok(c.sql("main",setup));
    let dump=c.dir.path().join("dump.sql");
    ok(c.run(&["dump",path(&c.db),"--output",path(&dump)]));
    let copy=c.dir.path().join("copy.pgarbor");
    ok(c.run(&["init",path(&copy)]));
    json_ok(c.run(&["--json","exec",path(&copy),"--branch","main","-c",globals]));
    ok(c.run(&["import",path(&dump),"--db",path(&copy)]));
    let again=c.dir.path().join("again.sql");
    ok(c.run(&["dump",path(&copy),"--output",path(&again)]));
    if !questions.is_empty() {
        let batch = questions.join(";\n");
        let dump_text = std::fs::read_to_string(&dump).unwrap();
        let ask = |db: &std::path::Path| json_ok(c.run(&["--json", "exec", path(db), "--branch", "main", "-c", &batch]));
        let lhs = ask(&c.db);
        let rhs = ask(&copy);
        for (i, question) in questions.iter().enumerate() {
            assert_eq!(lhs["statements"][i]["rows"], rhs["statements"][i]["rows"], "{question}\n{dump_text}");
        }
    }
}

#[test]
fn a_reload_keeps_what_partitions_and_children_have_of_their_own() {
    reloads_alike(
        "CREATE TABLE p(a int, b text) PARTITION BY LIST (a); CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1); \
         CREATE TABLE p2(b text, a int); ALTER TABLE p ATTACH PARTITION p2 FOR VALUES IN (2); \
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'; \
         CREATE TRIGGER tg BEFORE INSERT ON p FOR EACH ROW EXECUTE FUNCTION f(); ALTER TABLE p1 DISABLE TRIGGER tg; \
         ALTER TABLE p1 ALTER b SET NOT NULL; \
         CREATE TABLE par(x int, y int); CREATE TABLE ch() INHERITS (par); ALTER TABLE ch ALTER y SET NOT NULL; \
         INSERT INTO p VALUES (1,'one'), (2,'two')",
        &[
            "SELECT tgrelid::regclass::text, tgname, tgenabled, tgparentid <> 0 FROM pg_trigger ORDER BY 1",
            "SELECT conrelid::regclass::text, conname FROM pg_constraint WHERE contype = 'n' ORDER BY 1, 2",
            "SELECT * FROM p2",
            "SELECT inhrelid::regclass::text, inhparent::regclass::text FROM pg_inherits ORDER BY 1",
        ],
    );
}

#[test]
fn a_reload_keeps_settings_of_tables_rules_and_indexes() {
    reloads_alike(
        "REVOKE USAGE ON LANGUAGE plpgsql FROM public; COMMENT ON SCHEMA public IS 'hi'; \
         CREATE TABLE u(a text); ALTER TABLE u SET (toast.autovacuum_enabled=false); \
         CREATE TABLE w(a text); CREATE RULE r AS ON INSERT TO u DO INSTEAD INSERT INTO w VALUES (new.a); ALTER TABLE u DISABLE RULE r; \
         CREATE INDEX ui ON u(a); ALTER TABLE u CLUSTER ON ui; \
         CREATE INDEX wi ON w(lower(a)); ALTER INDEX wi ALTER COLUMN 1 SET STATISTICS 50; \
         CREATE TYPE ct AS (x int, y text); CREATE TABLE tc OF ct; ALTER TABLE tc ALTER x SET DEFAULT 7; ALTER TABLE tc ALTER y SET NOT NULL",
        &[
            "SELECT lanacl::text FROM pg_language WHERE lanname = 'plpgsql'",
            "SELECT obj_description('public'::regnamespace, 'pg_namespace')",
            "SELECT t.reloptions::text FROM pg_class c JOIN pg_class t ON t.oid = c.reltoastrelid WHERE c.relname = 'u'",
            "SELECT rulename, ev_enabled FROM pg_rewrite WHERE rulename = 'r'",
            "SELECT indisclustered FROM pg_index WHERE indexrelid = 'ui'::regclass",
            "SELECT attstattarget FROM pg_attribute WHERE attrelid = 'wi'::regclass",
            "SELECT reloftype::regtype::text FROM pg_class WHERE relname = 'tc'",
            "SELECT a.attname, a.attnotnull, pg_get_expr(d.adbin, d.adrelid) FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum WHERE a.attrelid = 'tc'::regclass AND a.attnum > 0 ORDER BY a.attnum",
        ],
    );
}

#[test]
fn a_reload_keeps_a_dropped_default_of_a_column_that_inherits_one() {
    // PostgreSQL 18.6: a child column that declares no default takes its parent's when the child is created,
    // so a default dropped from the child stays dropped only if the dump drops it again.
    reloads_alike(
        "CREATE TABLE par(x int DEFAULT 1); CREATE TABLE ch(x int) INHERITS (par); ALTER TABLE ch ALTER x DROP DEFAULT; \
         INSERT INTO ch DEFAULT VALUES; INSERT INTO par DEFAULT VALUES",
        &[
            "SELECT tableoid::regclass::text, x FROM par ORDER BY 1, 2",
            "SELECT attrelid::regclass::text, attname, atthasdef FROM pg_attribute WHERE attrelid IN ('ch'::regclass, 'par'::regclass) AND attnum > 0 ORDER BY 1, 2",
        ],
    );
}

#[test]
fn a_reload_loads_a_child_whose_parents_have_conflicting_defaults_now() {
    // PostgreSQL 18.6: a child of parents that now have different defaults for a column can only be created
    // if it declares the column, so the dump declares it with the default the child has.
    reloads_alike(
        "CREATE TABLE p1(x int DEFAULT 1); CREATE TABLE p2(x int DEFAULT 1); CREATE TABLE kid() INHERITS (p1, p2); \
         ALTER TABLE ONLY p1 ALTER x SET DEFAULT 2; INSERT INTO kid DEFAULT VALUES",
        &[
            "SELECT tableoid::regclass::text, x FROM p1 ORDER BY 1",
            "SELECT column_name, column_default FROM information_schema.columns WHERE table_name = 'kid' ORDER BY 1",
        ],
    );
}

#[test]
fn a_reload_keeps_the_privileges_of_an_aggregate() {
    // PostgreSQL 18.6: the revoked EXECUTE leaves proacl as {postgres=X/postgres}, and an aggregate's ACL is
    // read like a function's.
    reloads_alike(
        "CREATE FUNCTION sf(a int, b int) RETURNS int LANGUAGE sql AS 'SELECT a + b'; \
         CREATE AGGREGATE agg(int) (SFUNC = sf, STYPE = int, INITCOND = '0'); \
         REVOKE EXECUTE ON FUNCTION agg(int) FROM PUBLIC",
        &["SELECT proname, proacl::text FROM pg_proc WHERE proname IN ('agg', 'sf') ORDER BY 1"],
    );
}

#[test]
fn a_reload_keeps_the_generation_expression_of_a_partition() {
    // PostgreSQL 18.6: a partition may have its own generation expression; the row inserted through the
    // parent is stored as (2, 6) in the partition, where the parent's expression would give 4.
    reloads_alike(
        "CREATE TABLE gp(a int, g int GENERATED ALWAYS AS (a * 2) STORED) PARTITION BY RANGE (a); \
         CREATE TABLE gc(a int, g int GENERATED ALWAYS AS (a * 3) STORED); \
         ALTER TABLE gp ATTACH PARTITION gc FOR VALUES FROM (0) TO (10); \
         INSERT INTO gp VALUES (2)",
        &[
            "SELECT tableoid::regclass::text, a, g FROM gp ORDER BY 1, 2",
            "SELECT adrelid::regclass::text, pg_get_expr(adbin, adrelid) FROM pg_attrdef ORDER BY 1, 2",
        ],
    );
}

#[test]
fn a_schema_only_dump_creates_the_large_object_its_comment_names() {
    // PostgreSQL 18.6: lo_create(42) makes an empty large object; the comment on it is part of the schema.
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "SELECT lo_create(42); COMMENT ON LARGE OBJECT 42 IS 'kept'"));
    let dump = c.dir.path().join("dump.sql");
    ok(c.run(&["dump", path(&c.db), "--schema-only", "--output", path(&dump)]));
    let copy = c.dir.path().join("copy.pgarbor");
    ok(c.run(&["init", path(&copy)]));
    ok(c.run(&["import", path(&dump), "--db", path(&copy)]));
    let ask = |db: &std::path::Path| {
        let question = "SELECT m.oid, d.description FROM pg_largeobject_metadata m LEFT JOIN pg_description d ON d.objoid = m.oid AND d.classoid = 'pg_largeobject'::regclass";
        json_ok(c.run(&["--json", "exec", path(db), "--branch", "main", "-c", question]))["statements"][0]["rows"].clone()
    };
    assert_eq!(ask(&c.db), ask(&copy), "{}", std::fs::read_to_string(&dump).unwrap());
}

#[test]
fn a_schema_dump_and_a_data_dump_load_one_large_object_into_one_target() {
    // PostgreSQL 18.6: the data section creates a large object only when the schema has not, so the schema
    // and the data of one database load one after the other, and the object keeps its contents and comment.
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "SELECT lo_from_bytea(43, '\\x0102'); COMMENT ON LARGE OBJECT 43 IS 'kept'"));
    let schema = c.dir.path().join("schema.sql");
    let data = c.dir.path().join("data.sql");
    ok(c.run(&["dump", path(&c.db), "--schema-only", "--output", path(&schema)]));
    ok(c.run(&["dump", path(&c.db), "--data-only", "--output", path(&data)]));
    let copy = c.dir.path().join("copy.pgarbor");
    ok(c.run(&["init", path(&copy)]));
    ok(c.run(&["import", path(&schema), "--db", path(&copy)]));
    ok(c.run(&["import", path(&data), "--db", path(&copy)]));
    let ask = |db: &std::path::Path| {
        let question = "SELECT m.oid, encode(lo_get(m.oid), 'hex'), d.description FROM pg_largeobject_metadata m LEFT JOIN pg_description d ON d.objoid = m.oid AND d.classoid = 'pg_largeobject'::regclass";
        json_ok(c.run(&["--json", "exec", path(db), "--branch", "main", "-c", question]))["statements"][0]["rows"].clone()
    };
    assert_eq!(ask(&c.db), ask(&copy), "{}", std::fs::read_to_string(&data).unwrap());
}

#[test]
fn a_data_only_dump_loads_into_an_empty_target_with_its_large_object() {
    // PostgreSQL 18.6 writes the large object's lo_create in the data section, so the data alone creates it.
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "SELECT lo_from_bytea(43, '\\x0102')"));
    let data = c.dir.path().join("data.sql");
    ok(c.run(&["dump", path(&c.db), "--data-only", "--output", path(&data)]));
    let copy = c.dir.path().join("copy.pgarbor");
    ok(c.run(&["init", path(&copy)]));
    ok(c.run(&["import", path(&data), "--db", path(&copy)]));
    let question = "SELECT m.oid, encode(lo_get(m.oid), 'hex') FROM pg_largeobject_metadata m";
    let ask = |db: &std::path::Path| json_ok(c.run(&["--json", "exec", path(db), "--branch", "main", "-c", question]))["statements"][0]["rows"].clone();
    assert_eq!(ask(&c.db), ask(&copy), "{}", std::fs::read_to_string(&data).unwrap());
}

#[test]
fn a_reload_loads_the_identity_values_of_a_partition_that_inherits_always() {
    // PostgreSQL 18.6: the partition's id is GENERATED ALWAYS (inherited, not local), so a row with a saved
    // value needs OVERRIDING SYSTEM VALUE.
    reloads_alike(
        "CREATE TABLE ip(id int GENERATED ALWAYS AS IDENTITY, v text) PARTITION BY LIST (v); \
         CREATE TABLE ip1 PARTITION OF ip FOR VALUES IN ('x'); \
         INSERT INTO ip1 (id, v) OVERRIDING SYSTEM VALUE VALUES (7, 'x')",
        &["SELECT tableoid::regclass::text, id, v FROM ip ORDER BY 1, 2"],
    );
}

#[test]
fn a_reload_gives_a_serial_sequence_the_owner_and_grants_of_its_table() {
    // PostgreSQL 18.6: the owner of an owned sequence cannot be changed alone, and changing the table's owner
    // changes its sequences' owner too.
    // Roles are not in a dump, so the copy has the role before the dump is loaded, as a server would.
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE ROLE ow; CREATE TABLE st(id serial, v int); ALTER TABLE st OWNER TO ow; GRANT USAGE ON SEQUENCE st_id_seq TO PUBLIC"));
    let dump = c.dir.path().join("dump.sql");
    ok(c.run(&["dump", path(&c.db), "--output", path(&dump)]));
    let copy = c.dir.path().join("copy.pgarbor");
    ok(c.run(&["init", path(&copy)]));
    ok(c.run(&["--json", "exec", path(&copy), "--branch", "main", "-c", "CREATE ROLE ow"]));
    ok(c.run(&["import", path(&dump), "--db", path(&copy)]));
    let question = "SELECT relname, pg_get_userbyid(relowner), relacl::text FROM pg_class WHERE relname LIKE 'st%' ORDER BY 1";
    let ask = |db: &std::path::Path| json_ok(c.run(&["--json", "exec", path(db), "--branch", "main", "-c", question]))["statements"][0]["rows"].clone();
    assert_eq!(ask(&c.db), ask(&copy), "{}", std::fs::read_to_string(&dump).unwrap());
}

#[test]
fn a_reload_sets_the_statistics_of_an_index_on_a_materialized_view_after_the_view() {
    // PostgreSQL 18.6: the expression column of the index has the statistics target 50.
    reloads_alike(
        "CREATE TABLE mt(a int); CREATE MATERIALIZED VIEW mv AS SELECT a FROM mt; \
         CREATE INDEX mvi ON mv ((a + 1)); ALTER INDEX mvi ALTER COLUMN 1 SET STATISTICS 50",
        &["SELECT c.relname, a.attnum, a.attstattarget FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid WHERE c.relname = 'mvi' ORDER BY 1, 2"],
    );
}

#[test]
fn a_dump_refuses_a_column_expression_that_uses_a_user_operator() {
    // PostgreSQL 18.6: the generated column uses the operator, which the dump creates after the tables, so
    // the dump is refused and writes nothing.
    let c = Cli::new();
    c.init();
    json_ok(c.sql(
        "main",
        "CREATE FUNCTION addz(a int, b int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT a + b'; \
         CREATE OPERATOR %%% (FUNCTION = addz, LEFTARG = int, RIGHTARG = int); \
         CREATE TABLE ot(a int, g int GENERATED ALWAYS AS (a %%% 1) STORED)",
    ));
    let dump = c.dir.path().join("dump.sql");
    let refused = c.run(&["dump", path(&c.db), "--output", path(&dump)]);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(String::from_utf8_lossy(&refused.stderr).contains("user-defined operator"), "{refused:?}");
    assert!(!dump.exists());
}

#[test]
fn a_check_that_calls_a_definer_routine_sees_the_routine_owner_the_source_had() {
    // PostgreSQL 18.6: the owner of a routine is set when the routine is created, so a CHECK that adds it
    // checks the rows as the saved owner would, and the dump's CHECK sees the same owner as the source.
    // Roles are not in a dump, so the copy has the role before the dump is loaded, as a server would.
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE ROLE rt_owner; CREATE FUNCTION who() RETURNS name STABLE SECURITY DEFINER LANGUAGE sql AS 'SELECT current_user::name'; ALTER FUNCTION who() OWNER TO rt_owner; CREATE TABLE ck(v name, CONSTRAINT ck_who CHECK (who() = v)); INSERT INTO ck VALUES ('rt_owner')"));
    let dump = c.dir.path().join("dump.sql");
    ok(c.run(&["dump", path(&c.db), "--output", path(&dump)]));
    let copy = c.dir.path().join("copy.pgarbor");
    ok(c.run(&["init", path(&copy)]));
    ok(c.run(&["--json", "exec", path(&copy), "--branch", "main", "-c", "CREATE ROLE rt_owner"]));
    ok(c.run(&["import", path(&dump), "--db", path(&copy)]));
    let ask = |db: &std::path::Path| {
        let question = "SELECT p.proname, pg_get_userbyid(p.proowner), (SELECT string_agg(v, ',') FROM ck) FROM pg_proc p WHERE p.proname = 'who'";
        json_ok(c.run(&["--json", "exec", path(db), "--branch", "main", "-c", question]))["statements"][0]["rows"].clone()
    };
    assert_eq!(ask(&c.db), ask(&copy), "{}", std::fs::read_to_string(&dump).unwrap());
}

/// A foreign key names a unique index that no constraint owns. The index and its partitions'
/// attachments are still the dump's to write.
#[test]
fn a_reload_keeps_unique_indexes_that_only_a_foreign_key_names() {
    reloads_alike(
        "CREATE TABLE p(a int) PARTITION BY RANGE (a); CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10); \
         CREATE UNIQUE INDEX pi ON p(a); CREATE TABLE cp(a int REFERENCES p(a)); \
         CREATE TABLE s(a int); CREATE UNIQUE INDEX si ON s(a); CREATE TABLE cs(a int REFERENCES s(a)); \
         INSERT INTO p VALUES (1); INSERT INTO cp VALUES (1); INSERT INTO s VALUES (1); INSERT INTO cs VALUES (1)",
        &[
            "SELECT indexrelid::regclass::text, indisvalid, indisunique FROM pg_index WHERE indrelid::regclass::text IN ('p','p1','s') ORDER BY 1",
            "SELECT conrelid::regclass::text, conname, conindid::regclass::text FROM pg_constraint WHERE contype='f' ORDER BY 1, 2",
            "SELECT inhrelid::regclass::text, inhparent::regclass::text FROM pg_inherits ORDER BY 1",
        ],
    );
}

/// PostgreSQL builds indexes and refreshes materialized views as their owner, so a reload must set
/// the owner first: `f` fails for anyone else, and `m` records who ran its query.
#[test]
fn a_reload_runs_the_code_of_an_object_as_its_owner() {
    reloads_alike_into(
        "CREATE ROLE stack12_o; CREATE ROLE stack12_r",
        "CREATE SCHEMA s; GRANT USAGE, CREATE ON SCHEMA s TO stack12_o, stack12_r; SET ROLE stack12_o; \
         CREATE FUNCTION s.f(int) RETURNS int LANGUAGE plpgsql IMMUTABLE AS \
           $$BEGIN IF current_user <> 'stack12_o' THEN RAISE EXCEPTION 'f run by %', current_user; END IF; RETURN $1; END$$; \
         CREATE TABLE s.t(a int PRIMARY KEY, b int); CREATE INDEX ti ON s.t (s.f(b)); INSERT INTO s.t VALUES (1,1); \
         CREATE MATERIALIZED VIEW s.m AS SELECT current_user::text AS u, a FROM s.t; CREATE INDEX mi ON s.m (s.f(a)); \
         CREATE VIEW s.v AS SELECT a FROM s.t; CREATE MATERIALIZED VIEW s.mm AS SELECT current_user::text AS u FROM s.v; \
         REVOKE INSERT ON s.m FROM stack12_o; GRANT REFERENCES ON s.t TO stack12_r; RESET ROLE; \
         SET ROLE stack12_r; CREATE TABLE s.c(a int REFERENCES s.t); INSERT INTO s.c VALUES (1); RESET ROLE",
        &[
            "SELECT u, a FROM s.m",
            "SELECT u FROM s.mm",
            "SELECT relname, pg_get_userbyid(relowner), relacl::text FROM pg_class WHERE relnamespace = 's'::regnamespace ORDER BY 1",
        ],
    );
}

/// The rights and comments a reload needs: a column privilege, a default privilege, and comments on
/// a function, a constraint and a enum type. The lines are what PostgreSQL 18.6 writes for them.
#[test]
fn dump_writes_column_rights_default_rights_and_comments() {
    let c=Cli::new(); c.init();
    json_ok(c.sql("main","CREATE ROLE s2r; CREATE TABLE t(a int, b int, CONSTRAINT t_pos CHECK (a > 0)); GRANT SELECT(a) ON t TO s2r; CREATE FUNCTION f(int) RETURNS int LANGUAGE sql AS 'select $1'; COMMENT ON FUNCTION f(int) IS 'fn'; COMMENT ON CONSTRAINT t_pos ON t IS 'ck'; CREATE TYPE e AS ENUM ('x'); COMMENT ON TYPE e IS 'en'; ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO s2r;"));
    let dump=c.dir.path().join("dump.sql");
    ok(c.run(&["dump",path(&c.db),"--output",path(&dump)]));
    let text=std::fs::read_to_string(&dump).unwrap();
    for line in [
        "GRANT SELECT(a) ON TABLE public.t TO s2r;",
        "COMMENT ON FUNCTION public.f(integer) IS 'fn';",
        "COMMENT ON CONSTRAINT t_pos ON public.t IS 'ck';",
        "COMMENT ON TYPE public.e IS 'en';",
        "GRANT SELECT ON TABLES TO s2r;",
    ] {
        assert!(text.contains(line), "missing `{line}` in:\n{text}");
    }
}

/// An ordered-set aggregate defaults to READ_WRITE final functions, so only a READ_ONLY one is
/// written. PostgreSQL 18.6 `pg_dump` writes `FINALFUNC_MODIFY = READ_ONLY` for it and omits the
/// default; the reloaded catalog then stores `aggfinalmodify = 'r'`.
#[test]
fn dump_writes_a_non_default_final_modify_for_ordered_set_aggregates() {
    let c=Cli::new(); c.init();
    json_ok(c.sql("main","CREATE FUNCTION s2sf(int,int) RETURNS int LANGUAGE sql AS 'SELECT $1'; CREATE FUNCTION s2ff(int,int) RETURNS int LANGUAGE sql AS 'SELECT $1'; CREATE AGGREGATE s2os(int ORDER BY int) (SFUNC = s2sf, STYPE = int, FINALFUNC = s2ff, FINALFUNC_MODIFY = READ_ONLY); CREATE AGGREGATE s2ow(int ORDER BY int) (SFUNC = s2sf, STYPE = int, FINALFUNC = s2ff, FINALFUNC_MODIFY = READ_WRITE)"));
    let dump=c.dir.path().join("dump.sql");
    ok(c.run(&["dump",path(&c.db),"--output",path(&dump)]));
    let text=std::fs::read_to_string(&dump).unwrap();
    assert_eq!(text.matches("FINALFUNC_MODIFY").count(), 1, "only the READ_ONLY aggregate differs:\n{text}");
    let block = text.split("CREATE AGGREGATE public.s2os").nth(1).expect("s2os written");
    assert!(block.contains("FINALFUNC_MODIFY = READ_ONLY"), "{block}");
}

/// A column grant, a default privilege and a function comment are written as PostgreSQL 18.6
/// `pg_dump` writes them (oracle, same statements).
#[test]
fn dump_writes_column_grants_default_privileges_and_function_comments_as_pg_dump_does() {
    let c=Cli::new(); c.init();
    json_ok(c.sql("main","CREATE TABLE t(a int); GRANT SELECT (a) ON t TO PUBLIC; ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO PUBLIC; CREATE FUNCTION f() RETURNS int LANGUAGE sql RETURN 1; COMMENT ON FUNCTION f() IS 'one'"));
    let dump=c.dir.path().join("dump.sql");
    ok(c.run(&["dump",path(&c.db),"--output",path(&dump)]));
    let text=std::fs::read_to_string(&dump).unwrap();
    for line in [
        "GRANT SELECT(a) ON TABLE public.t TO PUBLIC;",
        "ALTER DEFAULT PRIVILEGES FOR ROLE postgres GRANT SELECT ON TABLES TO PUBLIC;",
        "COMMENT ON FUNCTION public.f() IS 'one';",
    ] {
        assert!(text.contains(line), "missing `{line}` in:\n{text}");
    }
}

/// An ACL with no entry is not the default one: the owner gave its own rights up, and a reload keeps it so.
#[test]
fn a_reload_keeps_empty_privileges() {
    reloads_alike_into(
        "CREATE ROLE stack12_o",
        "GRANT CREATE ON SCHEMA public TO stack12_o; SET ROLE stack12_o; SELECT lo_create(4242); \
         REVOKE ALL ON LARGE OBJECT 4242 FROM stack12_o; CREATE TABLE t(a int); REVOKE ALL ON t FROM stack12_o; \
         CREATE SEQUENCE q; REVOKE ALL ON q FROM stack12_o; RESET ROLE",
        &[
            "SELECT lomacl::text, array_ndims(lomacl), (SELECT count(*) FROM aclexplode(lomacl)) FROM pg_largeobject_metadata",
            "SELECT relname, relacl::text, array_ndims(relacl) FROM pg_class WHERE relname IN ('t', 'q') ORDER BY 1",
        ],
    );
}

/// A collation's ICU rules are part of its sort order: after a reload that dropped them, `b` and `a` sort as
/// they do without a tailoring. The original sorts b, z, a (PostgreSQL 18.6 gives the same).
#[test]
fn a_reload_keeps_the_icu_rules_that_set_a_collations_sort_order() {
    let question = "SELECT string_agg(x, ',' ORDER BY x COLLATE public.rev) FROM (VALUES ('a'),('b'),('z')) v(x)";
    let setup = "CREATE COLLATION public.rev (provider = icu, locale = 'und', rules = '&z<a')";
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", setup));
    let rows = json_ok(c.run(&["--json", "exec", path(&c.db), "--branch", "main", "-c", question]))["statements"][0]["rows"].to_string();
    assert!(rows.contains("b,z,a"), "{rows}");
    let dump = c.dir.path().join("dump.sql");
    ok(c.run(&["dump", path(&c.db), "--output", path(&dump)]));
    let text = std::fs::read_to_string(&dump).unwrap();
    assert!(text.contains("CREATE COLLATION public.rev (provider = icu, locale = 'und', rules = '&z<a');"), "{text}");
    reloads_alike(setup, &[question]);
}

/// The owner of an event trigger comes back on reload, after the trigger's state, as pg_dump writes it.
#[test]
fn a_reload_gives_an_event_trigger_back_its_owner() {
    let setup = "CREATE FUNCTION public.evf() RETURNS event_trigger LANGUAGE plpgsql AS 'BEGIN END'; \
                 CREATE EVENT TRIGGER et ON ddl_command_start EXECUTE FUNCTION public.evf(); \
                 ALTER EVENT TRIGGER et OWNER TO fix_connect_owner; ALTER EVENT TRIGGER et DISABLE";
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE ROLE fix_connect_owner SUPERUSER"));
    json_ok(c.sql("main", setup));
    let dump = c.dir.path().join("dump.sql");
    ok(c.run(&["dump", path(&c.db), "--output", path(&dump)]));
    let text = std::fs::read_to_string(&dump).unwrap();
    let at = |line: &str| text.find(line).unwrap_or_else(|| panic!("missing `{line}` in:\n{text}"));
    assert!(at("ALTER EVENT TRIGGER et DISABLE;") < at("ALTER EVENT TRIGGER et OWNER TO fix_connect_owner;"), "{text}");
    reloads_alike_into(
        "CREATE ROLE fix_connect_owner SUPERUSER",
        setup,
        &["SELECT e.evtname, r.rolname, e.evtenabled FROM pg_event_trigger e JOIN pg_roles r ON r.oid = e.evtowner"],
    );
}

/// A SQL-standard body that calls a user aggregate or operator is written after them, as PostgreSQL
/// requires: its body is checked when it is created.
#[test]
fn a_reload_writes_a_routine_after_the_user_aggregate_and_operator_it_calls() {
    reloads_alike(
        "CREATE FUNCTION s_add(int,int) RETURNS int LANGUAGE sql IMMUTABLE AS $$ SELECT $1 + $2 $$; \
         CREATE AGGREGATE s_sum(int) (SFUNC = s_add, STYPE = int, INITCOND = '0'); \
         CREATE FUNCTION s_mul(int,int) RETURNS int LANGUAGE sql IMMUTABLE AS $$ SELECT $1 * $2 $$; \
         CREATE OPERATOR ** (LEFTARG = int, RIGHTARG = int, FUNCTION = s_mul); \
         CREATE FUNCTION s_total(x int) RETURNS bigint LANGUAGE sql BEGIN ATOMIC SELECT s_sum(v.x) FROM (VALUES (1),(2)) v(x); END; \
         CREATE FUNCTION s_power(x int) RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT x ** 3; END",
        &["SELECT s_total(0)", "SELECT s_power(2)"],
    );
}

/// PostgreSQL writes a commutator that is not created yet as a shell, and the operator that names it
/// creates the shell on reload. A dump writes no shell of its own, so it does not stop.
#[test]
fn a_reload_accepts_an_operator_whose_commutator_is_only_a_shell() {
    reloads_alike(
        "CREATE FUNCTION s_lt(int,int) RETURNS bool LANGUAGE sql IMMUTABLE AS $$ SELECT $1 < $2 $$; \
         CREATE OPERATOR <<< (LEFTARG = int, RIGHTARG = int, FUNCTION = s_lt, COMMUTATOR = >>>, NEGATOR = >>=)",
        &["SELECT oprname FROM pg_operator WHERE oprname IN ('<<<', '>>>', '>>=') ORDER BY 1"],
    );
}

/// The event trigger is written after the REFRESH of the view, so it does not refuse it on reload.
#[test]
fn a_reload_refreshes_a_view_before_an_event_trigger_that_refuses_ddl_is_created() {
    reloads_alike(
        "CREATE TABLE s_t(a int); INSERT INTO s_t VALUES (1); \
         CREATE MATERIALIZED VIEW s_mv AS SELECT a FROM s_t; \
         CREATE FUNCTION s_block() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'blocked'; END $$; \
         CREATE EVENT TRIGGER s_et ON ddl_command_start EXECUTE FUNCTION s_block()",
        &["SELECT a FROM s_mv"],
    );
}

/// pg_dump --data-only writes no REFRESH: the rows of the views are not part of the data it writes.
#[test]
fn a_data_only_dump_does_not_refresh_a_view() {
    let c=Cli::new(); c.init();
    json_ok(c.sql("main","CREATE TABLE s_t(a int); INSERT INTO s_t VALUES (1); CREATE MATERIALIZED VIEW s_mv AS SELECT a FROM s_t"));
    let dump=c.dir.path().join("dump.sql");
    ok(c.run(&["dump",path(&c.db),"--data-only","--output",path(&dump)]));
    let text=std::fs::read_to_string(&dump).unwrap();
    assert!(text.contains("INSERT INTO public.s_t (a) VALUES (1);"), "{text}");
    assert!(!text.contains("REFRESH"), "{text}");
}

/// The owner of a routine that is written after the aggregates and operators is set after it too:
/// an owner statement before its CREATE would fail on reload.
#[test]
fn a_reload_sets_the_owner_of_a_routine_that_calls_a_user_operator_after_creating_it() {
    reloads_alike_into(
        "CREATE ROLE s_owner",
        "CREATE FUNCTION s_mul(int,int) RETURNS int LANGUAGE sql IMMUTABLE AS $$ SELECT $1 * $2 $$; \
         CREATE OPERATOR ** (LEFTARG = int, RIGHTARG = int, FUNCTION = s_mul); \
         CREATE FUNCTION s_power(x int) RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT x ** 3; END; \
         ALTER FUNCTION s_power(int) OWNER TO s_owner",
        &["SELECT s_power(2)", "SELECT p.proowner::regrole::text FROM pg_proc p WHERE p.proname = 's_power'"],
    );
}

/// An aggregate is owned with `ALTER AGGREGATE`, after it is created: `ALTER FUNCTION` names no aggregate.
#[test]
fn a_reload_sets_the_owner_of_an_aggregate_after_creating_it() {
    reloads_alike_into(
        "CREATE ROLE s_owner",
        "CREATE FUNCTION s_add(int,int) RETURNS int LANGUAGE sql IMMUTABLE AS $$ SELECT $1 + $2 $$; \
         CREATE AGGREGATE s_sum(int) (SFUNC = s_add, STYPE = int, INITCOND = '0'); \
         ALTER AGGREGATE s_sum(int) OWNER TO s_owner",
        &["SELECT p.proowner::regrole::text FROM pg_proc p WHERE p.proname = 's_sum'"],
    );
}

#[test]
fn dump_writes_collation_comments_and_reloads_them() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE COLLATION c_doc (provider = libc, locale = 'C'); COMMENT ON COLLATION c_doc IS 'custom sort'"));
    let dump = c.dir.path().join("dump.sql");
    ok(c.run(&["dump", path(&c.db), "--output", path(&dump)]));
    let text = std::fs::read_to_string(&dump).unwrap();
    assert!(text.contains("COMMENT ON COLLATION public.c_doc IS 'custom sort';"), "{text}");
    reloads_alike(
        "CREATE COLLATION c_doc (provider = libc, locale = 'C'); COMMENT ON COLLATION c_doc IS 'custom sort'",
        &["SELECT d.description FROM pg_description d JOIN pg_collation c ON c.oid = d.objoid AND d.classoid = 'pg_collation'::regclass WHERE c.collname = 'c_doc'"],
    );
}

#[test]
fn dump_grants_function_execute_before_expression_index_using_it() {
    let c = Cli::new();
    c.init();
    let globals = "CREATE ROLE fn_owner; CREATE ROLE idx_owner";
    let setup = "GRANT USAGE, CREATE ON SCHEMA public TO fn_owner, idx_owner; \
                 SET ROLE fn_owner; \
                 CREATE FUNCTION public.norm_name(text) RETURNS text LANGUAGE sql IMMUTABLE AS $$ SELECT lower($1) $$; \
                 REVOKE ALL ON FUNCTION public.norm_name(text) FROM PUBLIC; \
                 GRANT EXECUTE ON FUNCTION public.norm_name(text) TO idx_owner; \
                 RESET ROLE; \
                 SET ROLE idx_owner; \
                 CREATE TABLE public.items(id int PRIMARY KEY, name text); \
                 CREATE INDEX items_norm_idx ON public.items (public.norm_name(name)); \
                 INSERT INTO public.items VALUES (1, 'Foo'); \
                 RESET ROLE";
    json_ok(c.sql("main", globals));
    json_ok(c.sql("main", setup));
    let dump = c.dir.path().join("dump.sql");
    ok(c.run(&["dump", path(&c.db), "--output", path(&dump)]));
    let text = std::fs::read_to_string(&dump).unwrap();
    let at = |line: &str| text.find(line).unwrap_or_else(|| panic!("missing `{line}` in:\n{text}"));
    assert!(
        at("GRANT EXECUTE ON FUNCTION public.norm_name(text) TO idx_owner;") < at("CREATE INDEX items_norm_idx"),
        "expected function GRANT before expression index:\n{text}"
    );
    reloads_alike_into(
        globals,
        setup,
        &[
            "SELECT id, name FROM public.items ORDER BY id",
            "SELECT proacl::text FROM pg_proc WHERE proname = 'norm_name'",
            "SELECT indexrelid::regclass::text, indisvalid FROM pg_index WHERE indexrelid = 'items_norm_idx'::regclass",
        ],
    );
}

#[test]
fn a_reload_restores_schema_and_relation_privileges_before_expression_indexes() {
    let c = Cli::new();
    c.init();
    let globals = "CREATE ROLE lk_owner; CREATE ROLE idx_owner";
    let setup = "CREATE SCHEMA lk_schema; \
                 ALTER SCHEMA lk_schema OWNER TO lk_owner; \
                 REVOKE ALL ON SCHEMA lk_schema FROM PUBLIC; \
                 GRANT USAGE ON SCHEMA lk_schema TO idx_owner; \
                 GRANT CREATE ON SCHEMA public TO idx_owner; \
                 SET ROLE lk_owner; \
                 CREATE TABLE lk_schema.lk(k int PRIMARY KEY, v text); \
                 INSERT INTO lk_schema.lk VALUES (1, 'alpha'), (2, 'beta'); \
                 REVOKE ALL ON TABLE lk_schema.lk FROM PUBLIC; \
                 GRANT SELECT ON TABLE lk_schema.lk TO idx_owner; \
                 CREATE FUNCTION lk_schema.look(int) RETURNS text LANGUAGE sql IMMUTABLE AS \
                   $$ SELECT v FROM lk_schema.lk WHERE k = $1 $$; \
                 REVOKE ALL ON FUNCTION lk_schema.look(int) FROM PUBLIC; \
                 GRANT EXECUTE ON FUNCTION lk_schema.look(int) TO idx_owner; \
                 RESET ROLE; \
                 SET ROLE idx_owner; \
                 CREATE TABLE public.t(id int PRIMARY KEY, k int); \
                 CREATE INDEX t_look_idx ON public.t (lk_schema.look(k)); \
                 INSERT INTO public.t VALUES (1, 1), (2, 2); \
                 RESET ROLE";
    json_ok(c.sql("main", globals));
    json_ok(c.sql("main", setup));
    let dump = c.dir.path().join("dump.sql");
    ok(c.run(&["dump", path(&c.db), "--output", path(&dump)]));
    let text = std::fs::read_to_string(&dump).unwrap();
    let at = |line: &str| text.find(line).unwrap_or_else(|| panic!("missing `{line}` in:\n{text}"));
    let idx = at("CREATE INDEX t_look_idx");
    assert!(at("GRANT USAGE ON SCHEMA lk_schema TO idx_owner;") < idx, "schema GRANT must precede index:\n{text}");
    assert!(at("GRANT SELECT ON TABLE lk_schema.lk TO idx_owner;") < idx, "table GRANT must precede index:\n{text}");
    assert!(at("GRANT EXECUTE ON FUNCTION lk_schema.look(integer) TO idx_owner;") < idx, "routine GRANT must precede index:\n{text}");
    reloads_alike_into(
        globals,
        setup,
        &[
            "SELECT id, k FROM public.t ORDER BY id",
            "SELECT indexrelid::regclass::text, indisvalid FROM pg_index WHERE indexrelid = 't_look_idx'::regclass",
            "SELECT relacl::text FROM pg_class WHERE relname = 'lk'",
            "SELECT nspacl::text FROM pg_namespace WHERE nspname = 'lk_schema'",
        ],
    );
}
