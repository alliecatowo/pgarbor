//! PRIMARY KEY / UNIQUE / EXCLUDE of partitioned tables are enforced by an index on every partition.
use crate::support;
use pgarbor::{Database, Datum, Session};
use support::{execute, rows, session};

fn fails(s: &mut Session, sql: &str, code: &str, message: &str) {
    let err = s.simple_query(sql).expect_err(sql);
    assert_eq!((err.sqlstate.code(), err.message.as_str()), (code, message), "{sql}");
}

/// The rows of a query whose columns are all text.
fn texts(s: &mut Session, sql: &str) -> Vec<Vec<String>> {
    let text = |d: Datum| match d {
        Datum::Text(v) => v.to_string(),
        other => panic!("expected text from {sql}: {other:?}"),
    };
    rows(s, sql).into_iter().map(|r| r.into_iter().map(text).collect()).collect()
}

#[test]
fn keys_of_partitioned_tables_reach_old_and_new_partitions() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE p(id int, v text) PARTITION BY RANGE (id)");
    execute(s, "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)");
    fails(s, "ALTER TABLE p ADD UNIQUE (v)", "0A000", "unique constraint on partitioned table must include all partitioning columns");
    execute(s, "ALTER TABLE p ADD PRIMARY KEY (id)");
    execute(s, "CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (30) PARTITION BY RANGE (id)");
    execute(s, "CREATE TABLE p21 PARTITION OF p2 FOR VALUES FROM (10) TO (30)");
    execute(s, "INSERT INTO p VALUES (1, 'a'), (11, 'b')");
    for (id, index) in [(1, "p1_pkey"), (11, "p21_pkey")] {
        let message = format!("duplicate key value violates unique constraint \"{index}\"");
        fails(s, &format!("INSERT INTO p VALUES ({id}, 'x')"), "23505", &message);
    }
    execute(s, "INSERT INTO p VALUES (11, 'c') ON CONFLICT (id) DO UPDATE SET v = excluded.v");
    execute(s, "INSERT INTO p VALUES (1, 'z') ON CONFLICT ON CONSTRAINT p_pkey DO NOTHING");
    assert_eq!(rows(s, "SELECT id FROM p WHERE v IN ('a', 'c')").len(), 2);
    fails(s, "DROP INDEX p21_pkey", "2BP01", "cannot drop index p21_pkey because index p2_pkey requires it");
    fails(s, "DROP INDEX CONCURRENTLY p_pkey", "0A000", "cannot drop partitioned index \"p_pkey\" concurrently");
    execute(s, "ALTER TABLE p DROP CONSTRAINT p_pkey");
    execute(s, "INSERT INTO p VALUES (1, 'again'), (11, 'again')");
    fails(s, "CREATE UNIQUE INDEX ON p (id)", "23505", "could not create unique index \"p1_id_idx\"");
}

#[test]
fn exclusion_constraints_reach_partitions() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE p(id int, d date, t text) PARTITION BY RANGE (id)");
    execute(s, "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)");
    fails(
        s,
        "ALTER TABLE p ADD EXCLUDE USING btree (d WITH =)",
        "0A000",
        "unique constraint on partitioned table must include all partitioning columns",
    );
    execute(s, "ALTER TABLE p1 ADD CONSTRAINT mine EXCLUDE USING btree (id WITH =, d WITH =) DEFERRABLE");
    execute(s, "ALTER TABLE p ADD CONSTRAINT px EXCLUDE USING btree (id WITH =, d WITH =)");
    execute(s, "ALTER TABLE p ADD EXCLUDE USING btree (id WITH =) WHERE (t <> 'x')");
    execute(s, "CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (20)");
    // `mine` is adopted although it is deferrable, and stays non-inheritable.
    assert_eq!(
        texts(
            s,
            "SELECT conrelid::regclass::text, conname::text, coninhcount::text, conislocal::text, connoinherit::text, \
             pg_get_constraintdef(oid) FROM pg_constraint WHERE contype = 'x' ORDER BY 1, 2",
        ),
        [
            ["p", "p_id_excl", "0", "true", "true", "EXCLUDE USING btree (id WITH =) WHERE ((t <> 'x'::text))"],
            ["p", "px", "0", "true", "true", "EXCLUDE USING btree (id WITH =, d WITH =)"],
            ["p1", "mine", "1", "false", "true", "EXCLUDE USING btree (id WITH =, d WITH =) DEFERRABLE"],
            ["p1", "p1_id_excl", "1", "false", "false", "EXCLUDE USING btree (id WITH =) WHERE ((t <> 'x'::text))"],
            ["p2", "p2_id_d_excl", "1", "false", "false", "EXCLUDE USING btree (id WITH =, d WITH =)"],
            ["p2", "p2_id_excl", "1", "false", "false", "EXCLUDE USING btree (id WITH =) WHERE ((t <> 'x'::text))"],
        ]
    );
    execute(s, "INSERT INTO p VALUES (1, '2020-01-01', 'a'), (11, '2020-01-01', 'a')");
    let conflict = "conflicting key value violates exclusion constraint";
    fails(s, "INSERT INTO p VALUES (1, '2020-01-02', 'b')", "23P01", &format!("{conflict} \"p1_id_excl\""));
    fails(s, "INSERT INTO p VALUES (11, '2020-01-01', 'x')", "23P01", &format!("{conflict} \"p2_id_d_excl\""));
    execute(s, "INSERT INTO p VALUES (11, '2020-01-02', 'b') ON CONFLICT ON CONSTRAINT p_id_excl DO NOTHING");
    assert_eq!(rows(s, "SELECT id FROM p").len(), 2);
    fails(
        s,
        "ALTER TABLE p1 DROP CONSTRAINT p1_id_excl",
        "42P16",
        "cannot drop inherited constraint \"p1_id_excl\" of relation \"p1\"",
    );
    execute(s, "ALTER TABLE p DROP CONSTRAINT p_id_excl");
    execute(s, "INSERT INTO p VALUES (1, '2020-01-02', 'b'), (11, '2020-01-02', 'b')");
    fails(
        s,
        "ALTER TABLE p ADD EXCLUDE USING btree (id WITH =)",
        "23P01",
        "could not create exclusion constraint \"p1_id_excl\"",
    );
}

#[test]
fn keys_compare_the_partition_key_under_its_collation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE u(t text COLLATE \"C\") PARTITION BY LIST (t)");
    fails(
        s,
        "CREATE UNIQUE INDEX ON u (t COLLATE \"POSIX\")",
        "0A000",
        "unique constraint on partitioned table must include all partitioning columns",
    );
    execute(s, "CREATE UNIQUE INDEX ON u (t text_pattern_ops)");
    // The key's own collation counts, not the column's.
    execute(s, "CREATE TABLE k(t text) PARTITION BY RANGE (t COLLATE \"C\")");
    fails(
        s,
        "CREATE UNIQUE INDEX ON k (t)",
        "0A000",
        "unique constraint on partitioned table must include all partitioning columns",
    );
    execute(s, "CREATE UNIQUE INDEX ON k (t COLLATE \"C\")");
    execute(s, "CREATE TABLE r(r int4range) PARTITION BY LIST (r)");
    fails(
        s,
        "ALTER TABLE r ADD EXCLUDE USING gist (r WITH &&)",
        "0A000",
        "cannot match partition key to index on column \"r\" using non-equal operator \"&&\"",
    );
}

/// PostgreSQL ignores sort direction, storage parameters and index column names when it looks for
/// an index to adopt, but not operator families.
#[test]
fn partitions_adopt_equivalent_indexes() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE c(a int, b text) PARTITION BY RANGE (a)");
    execute(s, "CREATE TABLE c1 PARTITION OF c FOR VALUES FROM (0) TO (10)");
    execute(s, "CREATE INDEX c1_desc ON c1 (a DESC) WITH (fillfactor = 50)");
    execute(s, "CREATE INDEX c1_pattern ON c1 (b text_pattern_ops)");
    execute(s, "CREATE INDEX c_a ON c (a)");
    execute(s, "CREATE INDEX c_b ON c (b)");
    assert_eq!(
        texts(s, "SELECT inhrelid::regclass::text FROM pg_inherits WHERE inhparent IN ('c_a'::regclass, 'c_b'::regclass) ORDER BY 1"),
        [["c1_b_idx"], ["c1_desc"]]
    );
    // An index of a partitioned partition is adopted with the partitions it already has.
    execute(s, "CREATE TABLE c2 PARTITION OF c FOR VALUES FROM (10) TO (20) PARTITION BY RANGE (a)");
    execute(s, "CREATE TABLE c21 PARTITION OF c2 FOR VALUES FROM (10) TO (20)");
    execute(s, "CREATE INDEX c2_ab ON c2 (a, b)");
    execute(s, "CREATE INDEX c_ab ON c (a, b)");
    assert_eq!(rows(s, "SELECT 1 FROM pg_index WHERE indrelid = 'c21'::regclass AND indnatts = 2").len(), 1);
}

#[test]
fn a_new_partition_gets_the_parents_indexes_before_its_own() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE g(a int PRIMARY KEY, b int, UNIQUE (a, b)) PARTITION BY RANGE (a)");
    fails(
        s,
        "CREATE TABLE g1 PARTITION OF g (PRIMARY KEY (a)) FOR VALUES FROM (0) TO (10)",
        "42P16",
        "multiple primary keys for table \"g1\" are not allowed",
    );
    execute(s, "CREATE TABLE g2 PARTITION OF g (UNIQUE (a, b)) FOR VALUES FROM (10) TO (20)");
    assert_eq!(
        texts(
            s,
            "SELECT conname::text, coninhcount::text FROM pg_constraint \
             WHERE conrelid = 'g2'::regclass AND contype IN ('p', 'u') ORDER BY 1",
        ),
        [["g2_a_b_key", "1"], ["g2_a_b_key1", "0"], ["g2_pkey", "1"]]
        );
}

#[test]
fn only_adds_an_invalid_constraint_to_the_parent() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE o(a int, b int) PARTITION BY RANGE (a)");
    execute(s, "CREATE TABLE o1 PARTITION OF o FOR VALUES FROM (0) TO (10)");
    fails(
        s,
        "ALTER TABLE ONLY o ADD PRIMARY KEY (a)",
        "XX000",
        "column \"a\" of table \"o1\" is not marked NOT NULL",
    );
    execute(s, "ALTER TABLE o1 ALTER a SET NOT NULL");
    execute(s, "ALTER TABLE ONLY o ADD PRIMARY KEY (a)");
    execute(s, "ALTER TABLE ONLY o ADD CONSTRAINT ou UNIQUE (a, b)");
    assert_eq!(rows(s, "SELECT 1 FROM pg_index WHERE indrelid = 'o'::regclass AND NOT indisvalid").len(), 2);
    assert!(rows(s, "SELECT 1 FROM pg_index WHERE indrelid = 'o1'::regclass").is_empty());
    assert_eq!(
        texts(s, "SELECT coninhcount::text FROM pg_constraint WHERE conrelid = 'o1'::regclass AND contype = 'n'"),
        [["1"]]
    );
    fails(s, "CREATE TABLE f(a int REFERENCES o)", "42704", "there is no primary key for referenced table \"o\"");
    fails(
        s,
        "INSERT INTO o VALUES (1, 1) ON CONFLICT (a) DO NOTHING",
        "42P10",
        "there is no unique or exclusion constraint matching the ON CONFLICT specification",
    );
    // Partitions created later get the index all the same.
    execute(s, "CREATE TABLE o2 PARTITION OF o FOR VALUES FROM (10) TO (20)");
    execute(s, "INSERT INTO o VALUES (11, 1)");
    fails(s, "INSERT INTO o VALUES (11, 2)", "23505", "duplicate key value violates unique constraint \"o2_pkey\"");
    execute(s, "ALTER TABLE ONLY o DROP CONSTRAINT ou");
}

#[test]
fn adopting_a_partitioned_index_keeps_its_existing_leaf_index() {
    use pgarbor_types::Datum;
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p (x int, y int) PARTITION BY LIST(x)");
    execute(&mut s, "CREATE TABLE m PARTITION OF p FOR VALUES IN (1) PARTITION BY LIST(y)");
    execute(&mut s, "CREATE TABLE c PARTITION OF m FOR VALUES IN (2)");
    execute(&mut s, "CREATE INDEX ON m (x)");
    execute(&mut s, "CREATE INDEX ON p (x)");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_index WHERE indrelid = 'c'::regclass"), vec![vec![Datum::Int8(1)]]);
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_class WHERE relkind = 'I' AND relname IN ('p_x_idx', 'm_x_idx') AND relfilenode = 0 AND relpages = 0"), vec![vec![Datum::Int8(2)]]);
}

#[test]
fn unique_partition_index_must_use_the_partition_collation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p(x text COLLATE \"C\") PARTITION BY LIST(x)");
    fails(&mut s, "CREATE UNIQUE INDEX ON p(x COLLATE \"POSIX\")", "0A000", "unique constraint on partitioned table must include all partitioning columns");
    execute(&mut s, "CREATE UNIQUE INDEX ON p(x COLLATE \"C\")");
}

#[test]
fn root_index_adopts_existing_leaf_with_different_sort_order() {
    use pgarbor_types::Datum;
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p(a int) PARTITION BY LIST(a)");
    execute(&mut s, "CREATE TABLE c PARTITION OF p FOR VALUES IN(1)");
    execute(&mut s, "CREATE INDEX child_idx ON c(a DESC NULLS LAST)");
    execute(&mut s, "CREATE INDEX root_idx ON p(a ASC NULLS FIRST)");
    assert_eq!(rows(&mut s,"SELECT count(*) FROM pg_index WHERE indrelid='c'::regclass"),vec![vec![Datum::Int8(1)]]);
}

#[test]
fn routed_upsert_updates_columns_by_name_in_a_reordered_leaf() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE p (gone int, id int, a text, b text) PARTITION BY RANGE (id)",
        "ALTER TABLE p DROP COLUMN gone",
        // The partition has no dropped slot, so its column numbers differ from the parent's.
        "CREATE TABLE l PARTITION OF p FOR VALUES FROM (0) TO (100)",
        "CREATE UNIQUE INDEX ON p (id)",
        "INSERT INTO p VALUES (1, 'a', 'b')",
    ] {
        execute(&mut s, sql);
    }
    let row = |a: &str, b: &str| vec![vec![pgarbor_types::Datum::Int4(1), pgarbor_types::Datum::Text(a.into()), pgarbor_types::Datum::Text(b.into())]];
    assert_eq!(rows(&mut s, "INSERT INTO p VALUES (1, 'A', 'B') ON CONFLICT (id) DO UPDATE SET a = EXCLUDED.a RETURNING *"), row("A", "b"));
    assert_eq!(
        rows(&mut s,
            "INSERT INTO p VALUES (1, 'A2', 'B2') ON CONFLICT (id) DO UPDATE SET b = p.a || EXCLUDED.b \
             WHERE p.b = 'b' AND EXCLUDED.a = 'A2' RETURNING *"
        ),
        row("A", "AB2")
    );
    assert_eq!(rows(&mut s, "SELECT id, a, b FROM l"), row("A", "AB2"));
}

#[test]
fn a_nulls_not_distinct_index_backs_unique_but_not_a_primary_key() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE a (i int NOT NULL)");
    execute(s, "CREATE UNIQUE INDEX a_i ON a (i) NULLS NOT DISTINCT");
    fails(s, "ALTER TABLE a ADD PRIMARY KEY USING INDEX a_i", "42P16", "primary keys cannot use NULLS NOT DISTINCT indexes");
    execute(s, "ALTER TABLE a ADD UNIQUE USING INDEX a_i");
}

#[test]
fn a_permanent_table_cannot_inherit_from_a_temporary_one() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TEMP TABLE tp (i int)");
    execute(s, "CREATE TEMP TABLE tc (i int)");
    execute(s, "CREATE TABLE permanent (i int)");
    execute(s, "CREATE UNLOGGED TABLE unlogged (i int)");
    for child in ["permanent", "unlogged"] {
        let sql = format!("ALTER TABLE {child} INHERIT tp");
        fails(s, &sql, "42809", "cannot inherit from temporary relation \"tp\"");
    }
    execute(s, "ALTER TABLE tc INHERIT tp");
    execute(s, "ALTER TABLE tc NO INHERIT tp");
    execute(s, "ALTER TABLE tc INHERIT permanent");
}

#[test]
fn attach_partition_rejects_child_constraints_weaker_than_the_parents() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE p (i int CHECK (i > 0)) PARTITION BY LIST (i)");
    for (child, constraint, what) in [
        ("c1", "", "NOT VALID"),
        ("c2", "CHECK (i > 0) NO INHERIT", "non-inherited"),
        ("c3", "CHECK (i > 0) NOT ENFORCED", "NOT ENFORCED"),
    ] {
        execute(s, &format!("CREATE TABLE {child} (i int)"));
        execute(s, &format!("INSERT INTO {child} VALUES (-1)"));
        let constraint = if constraint.is_empty() { "CHECK (i > 0) NOT VALID" } else { constraint };
        if what == "non-inherited" {
            execute(s, &format!("DELETE FROM {child}"));
        }
        execute(s, &format!("ALTER TABLE {child} ADD CONSTRAINT p_i_check {constraint}"));
        let message = format!("constraint \"p_i_check\" conflicts with {what} constraint on child table \"{child}\"");
        fails(s, &format!("ALTER TABLE p ATTACH PARTITION {child} FOR VALUES IN (-1)"), "42P17", &message);
    }
    assert!(rows(s, "SELECT i FROM p").is_empty());
    execute(s, "CREATE TABLE c4 (i int CONSTRAINT p_i_check CHECK (i > 0))");
    execute(s, "ALTER TABLE p ATTACH PARTITION c4 FOR VALUES IN (1)");
    let inherited = "SELECT conislocal::text || ' ' || coninhcount::text FROM pg_constraint WHERE conrelid = 'c4'::regclass";
    assert_eq!(texts(s, inherited), [["false 1"]]);
}

#[test]
fn detach_partition_unlinks_constraints_from_the_parents() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE p (i int PRIMARY KEY) PARTITION BY LIST (i)");
    execute(s, "CREATE TABLE c PARTITION OF p FOR VALUES IN (1)");
    let links = "SELECT conname::text, (conparentid <> 0)::text, conislocal::text, coninhcount::text \
                 FROM pg_constraint WHERE conrelid = 'c'::regclass AND contype = 'p'";
    assert_eq!(texts(s, links), [["c_pkey", "true", "false", "1"]]);
    execute(s, "ALTER TABLE p DETACH PARTITION c");
    assert_eq!(texts(s, links), [["c_pkey", "false", "true", "0"]]);
}

#[test]
fn detach_drops_inherited_identity_from_the_whole_subtree() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE parent(id int GENERATED ALWAYS AS IDENTITY, k int) PARTITION BY RANGE (k)");
    execute(s, "CREATE TABLE mid(id int NOT NULL, k int) PARTITION BY RANGE (k)");
    execute(s, "CREATE TABLE early PARTITION OF mid FOR VALUES FROM (0) TO (10)");
    execute(s, "ALTER TABLE parent ATTACH PARTITION mid FOR VALUES FROM (0) TO (100)");
    // ATTACH marks only the attached table, so DETACH finds `early` without the identity.
    fails(s, "ALTER TABLE parent DETACH PARTITION mid", "55000", "column \"id\" of relation \"early\" is not an identity column");
    execute(s, "DROP TABLE early");
    execute(s, "CREATE TABLE sub PARTITION OF mid FOR VALUES FROM (0) TO (10) PARTITION BY RANGE (k)");
    execute(s, "CREATE TABLE leaf PARTITION OF sub FOR VALUES FROM (0) TO (10)");
    let identities = "SELECT count(*) FROM pg_attribute WHERE attname = 'id' AND attidentity <> '' \
        AND attrelid IN ('mid'::regclass, 'sub'::regclass, 'leaf'::regclass)";
    assert_eq!(rows(s, identities), vec![vec![Datum::Int8(3)]]);
    execute(s, "ALTER TABLE parent DETACH PARTITION mid");
    assert_eq!(rows(s, identities), vec![vec![Datum::Int8(0)]]);
    fails(s, "INSERT INTO leaf(k) VALUES (1)", "23502", "null value in column \"id\" of relation \"leaf\" violates not-null constraint");
}
