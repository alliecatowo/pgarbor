//! Wave 5C regression tests covering `opr_sanity`, `alter_table`, and `rowsecurity` diffs.
use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

fn text_rows(s: &mut pgarbor::Session, sql: &str) -> Vec<Vec<Option<String>>> {
    rows(s, sql)
        .into_iter()
        .map(|r| {
            r.into_iter()
                .map(|d| match d {
                    Datum::Null => None,
                    Datum::Bool(b) => Some(if b { "t".to_string() } else { "f".to_string() }),
                    Datum::Text(t) => Some(t),
                    other => Some(format!("{other:?}")),
                })
                .collect()
        })
        .collect()
}

fn plan_lines(s: &mut pgarbor::Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .map(|r| match &r[0] {
            Datum::Text(t) => t.clone(),
            other => format!("{other:?}"),
        })
        .collect()
}

#[test]
fn opr_sanity_aggfinalextra_and_empty_oidvector_dims() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");

    let mismatches = rows(
        &mut s,
        "SELECT a.aggfnoid::oid, p.proname, pfn.oid, pfn.proname \
         FROM pg_aggregate AS a, pg_proc AS p, pg_proc AS pfn \
         WHERE a.aggfnoid = p.oid AND a.aggfinalfn = pfn.oid AND \
           (pfn.proretset OR \
            CASE WHEN a.aggfinalextra THEN pfn.pronargs != p.pronargs + 1 \
                 ELSE pfn.pronargs != a.aggnumdirectargs + 1 END \
            OR (pfn.pronargs > 4))",
    );
    assert!(mismatches.is_empty(), "expected 0 agg finalfn mismatches, got {mismatches:?}");

    let count_diff = text_rows(
        &mut s,
        "SELECT p1.oid::regprocedure::text, p2.oid::regprocedure::text \
         FROM pg_proc AS p1, pg_proc AS p2 \
         WHERE p1.oid < p2.oid AND p1.proname = p2.proname AND \
           p1.prokind = 'a' AND p2.prokind = 'a' AND \
           array_dims(p1.proargtypes) != array_dims(p2.proargtypes) \
         ORDER BY 1",
    );
    assert_eq!(
        count_diff,
        vec![vec![Some("count(\"any\")".to_string()), Some("count()".to_string())]]
    );

    let dims = text_rows(
        &mut s,
        "SELECT array_dims(''::oidvector), array_dims('23'::oidvector), array_dims(''::int2vector)",
    );
    assert_eq!(
        dims,
        vec![vec![
            Some("[0:-1]".to_string()),
            Some("[0:0]".to_string()),
            Some("[0:-1]".to_string()),
        ]]
    );
}

#[test]
fn alter_table_partitioned_type_rebuild_recreates_oids_and_child_comments() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE at_partitioned (id int, name varchar(64), UNIQUE (id, name)) PARTITION BY HASH (id)",
    );
    execute(
        &mut s,
        "COMMENT ON CONSTRAINT at_partitioned_id_name_key ON at_partitioned IS 'parent constraint'",
    );
    execute(&mut s, "COMMENT ON INDEX at_partitioned_id_name_key IS 'parent index'");
    execute(
        &mut s,
        "CREATE TABLE at_partitioned_0 PARTITION OF at_partitioned FOR VALUES WITH (modulus 2, remainder 0)",
    );
    execute(
        &mut s,
        "COMMENT ON CONSTRAINT at_partitioned_0_id_name_key ON at_partitioned_0 IS 'child 0 constraint'",
    );
    execute(&mut s, "COMMENT ON INDEX at_partitioned_0_id_name_key IS 'child 0 index'");
    execute(
        &mut s,
        "CREATE TABLE at_partitioned_1 PARTITION OF at_partitioned FOR VALUES WITH (modulus 2, remainder 1)",
    );
    execute(
        &mut s,
        "COMMENT ON CONSTRAINT at_partitioned_1_id_name_key ON at_partitioned_1 IS 'child 1 constraint'",
    );
    execute(&mut s, "COMMENT ON INDEX at_partitioned_1_id_name_key IS 'child 1 index'");
    execute(&mut s, "INSERT INTO at_partitioned VALUES (1, 'foo'), (3, 'bar')");
    execute(
        &mut s,
        "CREATE TEMP TABLE old_oids AS SELECT relname, oid AS oldoid, relfilenode AS oldfilenode \
         FROM pg_class WHERE relname LIKE 'at_partitioned%'",
    );
    execute(&mut s, "ALTER TABLE at_partitioned ALTER COLUMN name TYPE varchar(127)");

    let cls = text_rows(
        &mut s,
        "SELECT c.relname::text, (c.oid = oldoid)::bool, \
           CASE c.relfilenode WHEN 0 THEN 'none' WHEN c.oid THEN 'own' WHEN oldfilenode THEN 'orig' ELSE 'OTHER' END, \
           obj_description(c.oid, 'pg_class') \
         FROM pg_class c LEFT JOIN old_oids USING (relname) \
         WHERE c.relname LIKE 'at_partitioned%' \
         ORDER BY c.relname",
    );
    assert_eq!(
        cls,
        vec![
            vec![Some("at_partitioned".into()), Some("t".into()), Some("none".into()), None],
            vec![Some("at_partitioned_0".into()), Some("t".into()), Some("own".into()), None],
            vec![Some("at_partitioned_0_id_name_key".into()), Some("f".into()), Some("own".into()), None],
            vec![Some("at_partitioned_1".into()), Some("t".into()), Some("own".into()), None],
            vec![Some("at_partitioned_1_id_name_key".into()), Some("f".into()), Some("own".into()), None],
            vec![
                Some("at_partitioned_id_name_key".into()),
                Some("f".into()),
                Some("none".into()),
                Some("parent index".into()),
            ],
        ]
    );

    let cons = text_rows(
        &mut s,
        "SELECT conname::text, obj_description(oid, 'pg_constraint') \
         FROM pg_constraint WHERE conname LIKE 'at_partitioned%' ORDER BY conname",
    );
    assert_eq!(
        cons,
        vec![
            vec![Some("at_partitioned_0_id_name_key".into()), None],
            vec![Some("at_partitioned_1_id_name_key".into()), None],
            vec![Some("at_partitioned_id_name_key".into()), Some("parent constraint".into())],
        ]
    );

    // Ensure rebuilt child indexes still enforce uniqueness and serve queries.
    let vals = text_rows(&mut s, "SELECT id::text, name::text FROM at_partitioned ORDER BY id");
    assert_eq!(
        vals,
        vec![
            vec![Some("1".into()), Some("foo".into())],
            vec![Some("3".into()), Some("bar".into())],
        ]
    );
}

#[test]
fn alter_table_storage_toast_removal_and_index_propagation() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE test_storage (a text, c text STORAGE plain)");
    assert_eq!(
        rows(&mut s, "SELECT reltoastrelid <> 0 FROM pg_class WHERE oid = 'test_storage'::regclass"),
        vec![vec![Datum::Bool(true)]]
    );
    execute(&mut s, "ALTER TABLE test_storage ALTER a SET STORAGE plain");
    execute(&mut s, "ALTER TABLE test_storage ADD b int DEFAULT random()::int");
    assert_eq!(
        rows(&mut s, "SELECT reltoastrelid <> 0 FROM pg_class WHERE oid = 'test_storage'::regclass"),
        vec![vec![Datum::Bool(false)]]
    );
    execute(&mut s, "ALTER TABLE test_storage ALTER a SET STORAGE default");
    assert_eq!(
        rows(&mut s, "SELECT reltoastrelid <> 0 FROM pg_class WHERE oid = 'test_storage'::regclass"),
        vec![vec![Datum::Bool(true)]]
    );
    execute(&mut s, "CREATE INDEX test_storage_idx ON test_storage (b, a)");
    execute(&mut s, "ALTER TABLE test_storage ALTER COLUMN a SET STORAGE external");
    let idx_storage = text_rows(
        &mut s,
        "SELECT attname::text, attstorage::text FROM pg_attribute \
         WHERE attrelid = 'test_storage_idx'::regclass AND attnum > 0 ORDER BY attnum",
    );
    assert_eq!(
        idx_storage,
        vec![
            vec![Some("b".into()), Some("p".into())],
            vec![Some("a".into()), Some("e".into())],
        ]
    );
}

#[test]
fn alter_table_fk_locks_referenced_pkey_in_access_share() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE alterlock (f1 int PRIMARY KEY, f2 text)");
    execute(&mut s, "INSERT INTO alterlock VALUES (1, 'a')");
    execute(&mut s, "CREATE TABLE alterlock2 (f1 int PRIMARY KEY, f2 text)");
    execute(&mut s, "INSERT INTO alterlock2 VALUES (1, 'b')");
    let query = "SELECT c.relname::text, l.mode::text \
                 FROM pg_locks l JOIN pg_class c ON l.relation = c.oid \
                 WHERE l.locktype = 'relation' AND c.relname LIKE 'alterlock%' \
                 ORDER BY c.relname, l.mode";

    execute(&mut s, "BEGIN");
    execute(&mut s, "ALTER TABLE alterlock2 ADD FOREIGN KEY (f1) REFERENCES alterlock (f1)");
    let add_locks = text_rows(&mut s, query);
    execute(&mut s, "ROLLBACK");
    assert!(
        add_locks.contains(&vec![Some("alterlock_pkey".into()), Some("AccessShareLock".into())]),
        "expected AccessShareLock on alterlock_pkey after ADD FK, got {add_locks:?}"
    );
    assert!(
        !add_locks.contains(&vec![Some("alterlock_pkey".into()), Some("RowShareLock".into())]),
        "unexpected RowShareLock on alterlock_pkey after ADD FK, got {add_locks:?}"
    );

    execute(&mut s, "BEGIN");
    execute(
        &mut s,
        "ALTER TABLE alterlock2 ADD CONSTRAINT alterlock2nv FOREIGN KEY (f1) REFERENCES alterlock (f1) NOT VALID",
    );
    execute(&mut s, "COMMIT");

    execute(&mut s, "BEGIN");
    execute(&mut s, "ALTER TABLE alterlock2 VALIDATE CONSTRAINT alterlock2nv");
    let val_locks = text_rows(&mut s, query);
    execute(&mut s, "ROLLBACK");
    assert_eq!(
        val_locks,
        vec![
            vec![Some("alterlock".into()), Some("RowShareLock".into())],
            vec![Some("alterlock2".into()), Some("ShareUpdateExclusiveLock".into())],
            vec![Some("alterlock2_pkey".into()), Some("AccessShareLock".into())],
            vec![Some("alterlock_pkey".into()), Some("AccessShareLock".into())],
        ]
    );
}

#[test]
fn rowsecurity_outer_join_removal_preserves_initplan() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE USER rls_oj_alice");
    execute(&mut s, "CREATE USER rls_oj_bob");
    execute(&mut s, "CREATE TABLE uaccount (pguser name PRIMARY KEY, seclevel int)");
    execute(&mut s, "INSERT INTO uaccount VALUES ('rls_oj_bob', 1)");
    execute(&mut s, "CREATE TABLE category (cid int PRIMARY KEY, cname text)");
    execute(&mut s, "CREATE TABLE document (did int PRIMARY KEY, cid int, dlevel int, dauthor name)");
    execute(&mut s, "ALTER TABLE document ENABLE ROW LEVEL SECURITY");
    execute(
        &mut s,
        "CREATE POLICY p1 ON document FOR SELECT USING (dlevel <= (SELECT seclevel FROM uaccount WHERE pguser = current_user))",
    );
    execute(&mut s, "GRANT SELECT ON category, document, uaccount TO rls_oj_bob");

    execute(&mut s, "SET SESSION AUTHORIZATION rls_oj_bob");
    let plan = plan_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT c.cid FROM category c LEFT JOIN document d ON c.cid = d.did",
    );
    assert_eq!(
        plan,
        vec![
            "Seq Scan on category c",
            "  InitPlan 1",
            "    ->  Index Scan using uaccount_pkey on uaccount",
            "          Index Cond: (pguser = CURRENT_USER)",
        ]
    );
}

#[test]
fn rowsecurity_sje_respects_check_as_user_and_preserves_initplans() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE USER rls_sje_alice");
    execute(&mut s, "CREATE USER rls_sje_bob");
    execute(&mut s, "CREATE TABLE ref_tbl (a int)");
    execute(&mut s, "INSERT INTO ref_tbl VALUES (1)");
    execute(&mut s, "CREATE TABLE rls_tbl (a int PRIMARY KEY)");
    execute(&mut s, "INSERT INTO rls_tbl VALUES (10)");
    execute(&mut s, "ALTER TABLE rls_tbl ENABLE ROW LEVEL SECURITY");
    execute(&mut s, "CREATE POLICY p1 ON rls_tbl USING (EXISTS (SELECT 1 FROM ref_tbl))");
    execute(&mut s, "GRANT SELECT ON ref_tbl TO rls_sje_bob");
    execute(&mut s, "GRANT SELECT ON rls_tbl TO rls_sje_bob");
    execute(&mut s, "CREATE VIEW rls_view AS SELECT * FROM rls_tbl");
    execute(&mut s, "ALTER VIEW rls_view OWNER TO rls_sje_bob");
    execute(&mut s, "GRANT SELECT ON rls_view TO rls_sje_alice");

    execute(&mut s, "SET enable_self_join_elimination = on");
    execute(&mut s, "SET SESSION AUTHORIZATION rls_sje_alice");
    let alice_plan = plan_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM rls_view r1, rls_view r2 WHERE r1.a = r2.a",
    );
    assert_eq!(
        alice_plan,
        vec![
            "Seq Scan on rls_tbl",
            "  Filter: (InitPlan 2).col1",
            "  InitPlan 1",
            "    ->  Seq Scan on ref_tbl",
            "  InitPlan 2",
            "    ->  Seq Scan on ref_tbl ref_tbl_1",
        ]
    );

    execute(&mut s, "SET SESSION AUTHORIZATION rls_sje_bob");
    let bob_plan = plan_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT * FROM rls_tbl r1, rls_view r2 WHERE r1.a = r2.a",
    );
    assert!(
        bob_plan.first().is_some_and(|l| l.contains("Join")),
        "expected join (no SJE when checkAsUser differs), got {bob_plan:?}"
    );
}

#[test]
fn rowsecurity_insert_subquery_scan_preserves_null_placeholder_output() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE USER rls_ins_alice");
    execute(&mut s, "CREATE SCHEMA regress_rls_schema AUTHORIZATION rls_ins_alice");
    execute(&mut s, "SET SESSION AUTHORIZATION rls_ins_alice");
    execute(&mut s, "SET search_path = regress_rls_schema");
    execute(&mut s, "CREATE TABLE rls_tbl (a int, b int, c int)");
    execute(&mut s, "CREATE POLICY p1 ON rls_tbl USING (rls_tbl >= ROW(1,1,1))");
    execute(&mut s, "ALTER TABLE rls_tbl ENABLE ROW LEVEL SECURITY");
    execute(&mut s, "ALTER TABLE rls_tbl FORCE ROW LEVEL SECURITY");
    execute(&mut s, "INSERT INTO rls_tbl SELECT 10, 20, 30");
    let plan = plan_lines(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) INSERT INTO rls_tbl SELECT * FROM (SELECT b, c FROM rls_tbl ORDER BY a) ss",
    );
    assert!(
        plan.iter().any(|l| l.contains("Output: ss.b, ss.c, NULL::integer")),
        "expected NULL::integer placeholder in Subquery Scan Output, got {plan:?}"
    );
}
