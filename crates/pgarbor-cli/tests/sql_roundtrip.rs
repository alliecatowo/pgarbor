#[path="process_support/mod.rs"] mod support;
use support::*;
use serde_json::json;

#[test]
fn exec_file_stops_at_first_error_and_reopen_sees_only_prior_writes() {
    let c=Cli::new(); c.init();
    json_ok(c.sql("main","CREATE TABLE script_data(id int)"));
    let script=c.dir.path().join("script.sql");
    std::fs::write(&script,"INSERT INTO script_data VALUES (1); SELECT FROM; INSERT INTO script_data VALUES (2);").unwrap();
    let report=c.run(&["--json","exec",path(&c.db),"-f",path(&script)]); code(&report,1);
    assert_eq!(c.rows("main","SELECT id FROM script_data ORDER BY id"),json!([[1]]));
}

#[test]
fn stdin_import_handles_semicolons_inside_values_and_persists() {
    let c=Cli::new(); c.init();
    let report=json_ok(c.input(&["--json","import","-","--db",path(&c.db)],"CREATE TABLE imported(value text);\nINSERT INTO imported VALUES ('a;b'), ('it''s fine');\n"));
    assert_eq!(report["statements_run"],2);
    assert_eq!(report["committed"],true);
    assert_eq!(c.rows("main","SELECT value FROM imported ORDER BY value"),json!([["a;b"],["it's fine"]]));
}

#[test]
fn single_transaction_import_rolls_back_schema_and_rows_on_error() {
    let c=Cli::new(); c.init();
    let output=c.input(&["--json","import","-","--single-transaction","--db",path(&c.db)],"CREATE TABLE rolled_back(id int);\nINSERT INTO rolled_back VALUES (1);\nSELECT FROM;\n");
    code(&output,1);
    sqlstate(c.sql("main","SELECT id FROM rolled_back"),"42P01");
}

#[test]
fn dump_import_roundtrip_preserves_schema_data_and_compaction() {
    let c=Cli::new(); c.init();
    json_ok(c.sql("main","CREATE TABLE roundtrip(id int PRIMARY KEY, value text); INSERT INTO roundtrip VALUES (1, 'a;b'), (2, 'quoted '' value')"));
    let dump=c.dir.path().join("dump.sql");
    ok(c.run(&["dump",path(&c.db),"--output",path(&dump)]));
    let text=std::fs::read_to_string(&dump).unwrap();
    assert!(text.contains("CREATE TABLE"));
    assert!(text.contains("INSERT INTO"));
    let dest=c.dir.path().join("imported.pga");
    ok(c.run(&["import",path(&dump),"--db",path(&dest),"--create"]));
    ok(c.run(&["compact",path(&dest)]));
    ok(c.run(&["verify",path(&dest)]));
    let report=json_ok(c.run(&["--json","exec",path(&dest),"-c","SELECT id, value FROM roundtrip ORDER BY id"]));
    assert_eq!(report["statements"][0]["rows"],json!([[1,"a;b"],[2,"quoted ' value"]]));
}

#[test]
fn copy_import_stream_preserves_rows() {
    let c=Cli::new(); c.init();
    let output=c.input(&["import","-","--db",path(&c.db)],"CREATE TABLE copied(id int, value text);\nCOPY copied FROM stdin;\n1\talpha\n2\tbeta\n\\.\n");
    ok(output);
    assert_eq!(c.rows("main","SELECT id, value FROM copied ORDER BY id"),json!([[1,"alpha"],[2,"beta"]]));
}

#[test]
fn unsupported_dump_inventory_never_publishes_partial_file() {
    let c=Cli::new();c.init();
    json_ok(c.sql("main","CREATE TABLE supported(id int); CREATE SEQUENCE unsupported; CREATE SEQUENCE also_unsupported"));
    let dump=c.dir.path().join("must-not-exist.sql");
    let output=c.run(&["dump",path(&c.db),"--output",path(&dump)]);
    code(&output,8);
    assert!(!dump.exists(),"partial dump was published");
    let stderr=String::from_utf8_lossy(&output.stderr);

    assert!(stderr.contains("public.unsupported (sequence)"),"{stderr}");
    assert!(stderr.contains("public.also_unsupported (sequence)"),"{stderr}");
    assert!(!stderr.contains("public.supported"),"{stderr}");
    assert!(stderr.contains("hint:"),"{stderr}");
}

#[test]
fn serial_column_dump_refusal_names_its_sequence() {
    let c=Cli::new();c.init();
    json_ok(c.sql("main","CREATE TABLE items(id serial PRIMARY KEY, label text)"));
    let output=c.run(&["--json","dump",path(&c.db),"--output",path(&c.dir.path().join("serial.sql"))]);
    code(&output,8);
    let stderr=String::from_utf8_lossy(&output.stderr);
    let error:serde_json::Value=serde_json::from_str(stderr.trim()).unwrap();
    assert_eq!(error["error"]["exit_code"],8);
    assert_eq!(error["error"]["sqlstate"],"0A000");
    assert!(error["error"]["message"].as_str().unwrap().contains("public.items_id_seq (sequence)"),"{stderr}");
    assert!(error["error"]["hint"].as_str().is_some_and(|h|h.contains("serial")),"{stderr}");
}

#[test]
fn malformed_copy_rolls_back_single_transaction_import() {
    let c=Cli::new();c.init();
    let output=c.input(&["import","-","--single-transaction","--db",path(&c.db)],"CREATE TABLE copied(id int);\nCOPY copied FROM stdin;\nnot-an-integer\n\\.\n");
    code(&output,1);
    sqlstate(c.sql("main","SELECT * FROM copied"),"42P01");
}

#[test]
fn dump_import_replays_multi_schema_forward_and_self_fks_indexes_and_special_literals() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql(
        "main",
        concat!(
            "CREATE SCHEMA app;",
            "CREATE TABLE app.a (",
            "  id int PRIMARY KEY,",
            "  b_id int,",
            "  code text CONSTRAINT a_code_nn NOT NULL DEFAULT 'def',",
            "  amount numeric(10, 2) CHECK (amount >= 0),",
            "  flag boolean,",
            "  raw bytea,",
            "  meta jsonb,",
            "  note text,",
            "  CONSTRAINT a_code_uniq UNIQUE (code)",
            ");",
            "CREATE TABLE app.b (",
            "  id int PRIMARY KEY,",
            "  parent_id int,",
            "  name text NOT NULL",
            ");",
            "ALTER TABLE app.b ADD CONSTRAINT b_parent_fk FOREIGN KEY (parent_id) REFERENCES app.b(id);",
            "ALTER TABLE app.a ADD CONSTRAINT a_b_fkey FOREIGN KEY (b_id) REFERENCES app.b(id);",
            "CREATE INDEX a_note_idx ON app.a (note);",
            "INSERT INTO app.b (id, parent_id, name) VALUES (1, NULL, 'root'), (2, 1, 'child');",
            "INSERT INTO app.a (id, b_id, code, amount, flag, raw, meta, note) VALUES ",
            "  (1, 2, 'c1', 12.50, true, '\\x00ffab'::bytea, '{\"k\":\"v\",\"arr\":[1,true,null]}'::jsonb, E'semi; quote'' slash\\\\ line1\\nline2\\rcr'),",
            "  (2, NULL, DEFAULT, NULL, false, NULL, NULL, NULL);"
        ),
    ));

    let before_a = c.rows("main", "SELECT id, b_id, code, amount, flag, raw, meta, note FROM app.a ORDER BY id");
    let before_b = c.rows("main", "SELECT id, parent_id, name FROM app.b ORDER BY id");
    assert_eq!(
        before_a,
        json!([
            [1, 2, "c1", "12.50", true, "\\x00ffab", {"k": "v", "arr": [1, true, null]}, "semi; quote' slash\\ line1\nline2\rcr"],
            [2, null, "def", null, false, null, null, null]
        ])
    );
    assert_eq!(before_b, json!([[1, null, "root"], [2, 1, "child"]]));

    let dump = c.dir.path().join("portable.sql");
    ok(c.run(&["dump", path(&c.db), "--output", path(&dump)]));
    let text = std::fs::read_to_string(&dump).unwrap();
    let pk_b_pos = text.find("ALTER TABLE app.b ADD CONSTRAINT b_pkey PRIMARY KEY").expect("b_pkey in dump");
    let idx_pos = text.find("CREATE INDEX a_note_idx").expect("a_note_idx in dump");
    let fk_a_pos = text.find("ALTER TABLE app.a ADD CONSTRAINT a_b_fkey FOREIGN KEY").expect("a_b_fkey in dump");
    let fk_b_pos = text.find("ALTER TABLE app.b ADD CONSTRAINT b_parent_fk FOREIGN KEY").expect("b_parent_fk in dump");
    assert!(pk_b_pos < fk_a_pos, "referenced PK must precede forward FK:\n{text}");
    assert!(pk_b_pos < fk_b_pos, "referenced PK must precede self FK:\n{text}");
    assert!(idx_pos < fk_a_pos && idx_pos < fk_b_pos, "indexes must precede FKs:\n{text}");

    let dest = c.dir.path().join("replayed.pga");
    ok(c.run(&["import", path(&dump), "--db", path(&dest), "--create"]));
    ok(c.run(&["verify", path(&dest)]));

    let dest_rows = |sql: &str| {
        let report = json_ok(c.run(&["--json", "exec", path(&dest), "-c", sql]));
        assert_eq!(report["ok"], true, "{report}");
        report["statements"].as_array().unwrap().last().unwrap()["rows"].clone()
    };
    assert_eq!(dest_rows("SELECT id, b_id, code, amount, flag, raw, meta, note FROM app.a ORDER BY id"), before_a);
    assert_eq!(dest_rows("SELECT id, parent_id, name FROM app.b ORDER BY id"), before_b);
    assert_eq!(
        dest_rows("SELECT c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = 'app' AND c.relname = 'a_note_idx' AND c.relkind = 'i'"),
        json!([["a_note_idx"]])
    );

    // Replayed constraints must actively enforce FK, self-FK, UNIQUE, CHECK, and NOT NULL.
    sqlstate(c.run(&["--json", "exec", path(&dest), "-c", "INSERT INTO app.a (id, b_id, code) VALUES (99, 999, 'bad_fk')"]), "23503");
    sqlstate(c.run(&["--json", "exec", path(&dest), "-c", "INSERT INTO app.b (id, parent_id, name) VALUES (99, 999, 'bad_self_fk')"]), "23503");
    sqlstate(c.run(&["--json", "exec", path(&dest), "-c", "INSERT INTO app.a (id, b_id, code) VALUES (98, 1, 'c1')"]), "23505");
    sqlstate(c.run(&["--json", "exec", path(&dest), "-c", "INSERT INTO app.a (id, b_id, code, amount) VALUES (97, 1, 'neg', -1.00)"]), "23514");
    sqlstate(c.run(&["--json", "exec", path(&dest), "-c", "INSERT INTO app.a (id, b_id, code) VALUES (96, 1, NULL)"]), "23502");
}

#[test]
fn dump_safely_refuses_inheritance_policies_and_extensibility_without_publishing() {
    let cases = [
        ("inherits", "CREATE TABLE p(a int); CREATE TABLE c(b int) INHERITS (p);"),
        ("policy", "CREATE TABLE t(a int); CREATE POLICY p ON t FOR SELECT USING (a > 0);"),
        ("operator", "CREATE OPERATOR === (LEFTARG = int4, RIGHTARG = int4, FUNCTION = int4eq);"),
        ("collation", "CREATE COLLATION mycoll FROM \"C\";"),
    ];
    for (label, sql) in cases {
        let c = Cli::new();
        c.init();
        json_ok(c.sql("main", sql));
        let dump = c.dir.path().join(format!("{label}.sql"));
        let output = c.run(&["dump", path(&c.db), "--output", path(&dump)]);
        code(&output, 8);
        assert!(!dump.exists(), "partial dump was published for {label}");
    }
}
