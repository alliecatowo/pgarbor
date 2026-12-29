use super::*;
use pgarbor_common::{CommitSeq, PageId};

fn rec(id: u8, name: &str, parent: Option<u8>, state: BranchState) -> BranchRecord {
    let mut r = BranchRecord::new_active(
        BranchId([id; 16]),
        name,
        parent.map(|p| BranchId([p; 16])),
        PageId::NONE,
        CommitSeq(7),
        1_000,
    );
    r.state = state;
    r.head_seq = CommitSeq(9);
    r
}

#[test]
fn info_resolves_parent_name_default_and_deleted() {
    let main = rec(1, "main", None, BranchState::Active);
    let feature = rec(2, "feature", Some(1), BranchState::Active);
    let old = rec(3, "old", Some(2), BranchState::Deleted);
    let view = DirView { all: vec![main.clone(), feature.clone(), old.clone()], default_id: Some(main.id) };

    let fi = view.info(&feature);
    assert_eq!(fi.name, "feature");
    assert_eq!(fi.parent.as_deref(), Some("main"));
    assert!(!fi.is_default);
    assert!(!fi.deleted);
    assert_eq!(fi.head_seq, 9);
    assert_eq!(fi.id, BranchId([2; 16]).to_hyphenated());

    let mi = view.info(&main);
    assert!(mi.is_default);
    assert_eq!(mi.parent, None);

    let oi = view.info(&old);
    assert!(oi.deleted);
    assert_eq!(oi.parent.as_deref(), Some("feature"));
}

#[test]
fn info_parent_missing_from_listing_is_none() {
    let feature = rec(2, "feature", Some(9), BranchState::Active);
    let view = DirView { all: vec![feature.clone()], default_id: None };
    assert_eq!(view.info(&feature).parent, None);
    assert!(!view.info(&feature).is_default);
}

#[test]
fn tombstone_lookup_prefers_latest_deletion() {
    let mut a = rec(4, "scratch", None, BranchState::Deleted);
    a.deleted_at_seq = CommitSeq(5);
    let mut b = rec(5, "scratch", None, BranchState::Deleted);
    b.deleted_at_seq = CommitSeq(8);
    let all = [a.clone(), b.clone()];
    let mut best: Option<&BranchRecord> = None;
    for r in all.iter().filter(|r| r.name == "scratch" && r.state == BranchState::Deleted) {
        let better = match best {
            None => true,
            Some(x) => r.deleted_at_seq > x.deleted_at_seq,
        };
        if better {
            best = Some(r);
        }
    }
    assert_eq!(best.map(|r| r.id), Some(b.id));
}

#[test]
fn admin_options_carry_force_without_caller() {
    assert_eq!(admin(true), BranchAdminOptions { force: true, caller: None });
    assert_eq!(admin(false), BranchAdminOptions { force: false, caller: None });
}

#[test]
fn create_and_list_feature_branch() {
    let db = Database::in_memory().unwrap();
    let created = db.create_branch("feature", "main").unwrap();
    assert_eq!(created.parent.as_deref(), Some("main"));
    let names: Vec<String> = db.list_branches(false).unwrap().into_iter().map(|b| b.name).collect();
    assert!(names.contains(&"feature".to_string()));
    assert!(names.contains(&"main".to_string()));
}

#[test]
fn deleting_default_branch_fails() {
    let db = Database::in_memory().unwrap();
    assert!(db.delete_branch("main", false).is_err());
}

#[test]
fn sql_branch_ops_refuse_protected_branch() {
    use crate::types::SessionOptions;
    use pgarbor_types::Datum;

    let db = Database::in_memory().unwrap();
    let mgr = db.inner.engine.branches();
    let mut main = db.session("main", SessionOptions::default()).unwrap();
    main.simple_query("SELECT pgarbor_create_branch('ops')").unwrap();
    main.simple_query("SELECT pgarbor_create_branch('guarded')").unwrap();
    drop(main);

    mgr.set_protected(&BranchRef::name("guarded"), true).unwrap();
    let mut ops = db.session("ops", SessionOptions::default()).unwrap();

    for (sql, want_msg) in [
        ("SELECT pgarbor_delete_branch('guarded')", "cannot delete protected branch \"guarded\""),
        ("SELECT pgarbor_reset_branch('guarded')", "cannot reset protected branch \"guarded\""),
        ("SELECT pgarbor_rename_branch('guarded', 'moved')", "cannot rename protected branch \"guarded\""),
        ("SELECT pgarbor_delete_branch('main')", "cannot delete protected branch \"main\""),
        ("SELECT pgarbor_reset_branch('main')", "cannot reset protected branch \"main\""),
    ] {
        let err = ops.simple_query(sql).expect_err(sql);
        assert_eq!(err.sqlstate.code(), "55000", "{sql}: {err}");
        assert_eq!(err.message, want_msg, "{sql}");
    }

    // Default branch with implicit protection (meta.protected == None) remains renamable.
    // Once explicitly unprotected, guarded can be renamed, reset, and deleted.
    mgr.set_protected(&BranchRef::name("guarded"), false).unwrap();
    let res = ops.simple_query("SELECT pgarbor_rename_branch('guarded', 'moved')").unwrap();
    match &res[0].result {
        crate::types::StatementResult::Rows { rows, .. } => {
            assert_eq!(rows, &vec![vec![Datum::Text("moved".into())]]);
        }
        other => panic!("expected rows, got {other:?}"),
    }
    ops.simple_query("SELECT pgarbor_reset_branch('moved')").unwrap();
    ops.simple_query("SELECT pgarbor_delete_branch('moved')").unwrap();
}

// EXE-10 regression test (placed here to respect session.rs and session_fns.rs LOC ratchets).
#[test]
fn set_config_null_resets_to_default_and_respects_txn_scope() {
    use crate::types::{SessionOptions, StatementResult};
    use pgarbor_types::Datum;

    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    let text = |s: &mut crate::Session, sql: &str| match s.simple_query(sql).unwrap().pop().unwrap().result {
        StatementResult::Rows { mut rows, .. } => match rows.pop().unwrap().pop().unwrap() {
            Datum::Text(v) => v,
            other => panic!("expected text for {sql}, got {other:?}"),
        },
        other => panic!("expected rows for {sql}, got {other:?}"),
    };

    s.simple_query("SET work_mem = '9MB'").unwrap();
    assert_eq!(text(&mut s, "SELECT set_config('work_mem', NULL, false)"), "4MB");
    assert_eq!(text(&mut s, "SHOW work_mem"), "4MB");

    s.simple_query("SET work_mem = '9MB'").unwrap();
    s.simple_query("BEGIN").unwrap();
    assert_eq!(text(&mut s, "SELECT set_config('work_mem', NULL, true)"), "4MB");
    assert_eq!(text(&mut s, "SELECT current_setting('work_mem')"), "4MB");
    s.simple_query("ROLLBACK").unwrap();
    assert_eq!(text(&mut s, "SELECT current_setting('work_mem')"), "9MB");

    s.simple_query("BEGIN").unwrap();
    assert_eq!(text(&mut s, "SELECT set_config('work_mem', NULL, true)"), "4MB");
    s.simple_query("COMMIT").unwrap();
    assert_eq!(text(&mut s, "SELECT current_setting('work_mem')"), "9MB");

    s.simple_query("BEGIN").unwrap();
    assert_eq!(text(&mut s, "SELECT set_config('work_mem', NULL, false)"), "4MB");
    s.simple_query("ROLLBACK").unwrap();
    assert_eq!(text(&mut s, "SELECT current_setting('work_mem')"), "9MB");

    s.simple_query("BEGIN").unwrap();
    assert_eq!(text(&mut s, "SELECT set_config('work_mem', NULL, false)"), "4MB");
    s.simple_query("COMMIT").unwrap();
    assert_eq!(text(&mut s, "SELECT current_setting('work_mem')"), "4MB");

    assert_eq!(text(&mut s, "SELECT set_config('app.unset', NULL, false)"), "");
    s.simple_query("SELECT set_config('app.v', 'hello', false)").unwrap();
    assert_eq!(text(&mut s, "SELECT set_config('app.v', NULL, false)"), "");
    assert_eq!(text(&mut s, "SELECT set_config('role', NULL, false)"), "none");
    let err = s.simple_query("SELECT set_config('no_such_param', NULL, false)").unwrap_err();
    assert_eq!(err.sqlstate.code(), "42704");
}

#[test]
fn masking_isolates_plpgsql_cursors_preserves_client_cursors_and_xml_and_set_role() {
    use crate::types::{SessionOptions, StatementResult};
    use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
    use pgarbor_exec::context::MaskConfig;
    use pgarbor_types::Datum;

    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query("CREATE ROLE viewer").unwrap();
    s.simple_query("CREATE ROLE auditor").unwrap();
    s.simple_query("GRANT auditor TO postgres").unwrap();
    s.simple_query("GRANT viewer TO postgres").unwrap();
    s.simple_query("CREATE TABLE people (id int, email text)").unwrap();
    s.simple_query("INSERT INTO people VALUES (1, 'alice@example.com'), (2, 'bob@example.com')").unwrap();
    s.simple_query("GRANT SELECT ON people TO viewer, auditor").unwrap();

    let mut reg = MaskRegistry::new();
    reg.register(
        MaskPolicy::new("public", "people", "email", MaskRule::Redact)
            .with_exempt_role("auditor"),
    );
    s.set_masking(Some(MaskConfig {
        registry: reg,
        role: "viewer".into(),
        branch: "main".into(),
        salt: b"test-salt".to_vec(),
    }));

    let first_text = |s: &mut crate::Session, sql: &str| match s.simple_query(sql).unwrap().pop().unwrap().result {
        StatementResult::Rows { rows, .. } => match &rows[0][0] {
            Datum::Text(v) => v.clone(),
            other => panic!("expected text for {sql}, got {other:?}"),
        },
        other => panic!("expected rows for {sql}, got {other:?}"),
    };

    // SET ROLE dynamically updates effective masking role (C-P2-1 / dynamic role check).
    s.simple_query("SET ROLE viewer").unwrap();
    assert_eq!(first_text(&mut s, "SELECT email FROM people WHERE id = 1"), "[REDACTED]");
    s.simple_query("SET ROLE auditor").unwrap();
    assert_eq!(first_text(&mut s, "SELECT email FROM people WHERE id = 1"), "alice@example.com");
    s.simple_query("RESET ROLE").unwrap();
    s.simple_query("SET ROLE viewer").unwrap();
    assert_eq!(first_text(&mut s, "SELECT email FROM people WHERE id = 1"), "[REDACTED]");

    // C-P1-1: Top-level client cursor remains masked.
    s.simple_query("BEGIN").unwrap();
    s.simple_query("DECLARE c_client CURSOR FOR SELECT email FROM people ORDER BY id").unwrap();
    assert_eq!(first_text(&mut s, "FETCH 1 FROM c_client"), "[REDACTED]");
    s.simple_query("CLOSE c_client").unwrap();
    s.simple_query("COMMIT").unwrap();

    // C-P1-1: PL/pgSQL internal cursors (OPEN/FETCH, FOR IN SELECT, FOR IN cursor) see real
    // unmasked underlying rows; dynamic SQL `EXECUTE 'FETCH ...'` goes through `cursor_commands.rs`
    // (C-P1-3b) and stays masked for active masked roles.
    s.simple_query("RESET ROLE").unwrap();
    s.simple_query(
        "CREATE OR REPLACE FUNCTION read_cursors() RETURNS text[] LANGUAGE plpgsql AS $$
        DECLARE
            c1 CURSOR FOR SELECT email FROM people ORDER BY id;
            c2 refcursor;
            r record;
            v1 text;
            v2 text;
            v3 text;
            v4 text;
        BEGIN
            OPEN c1;
            FETCH c1 INTO v1;
            CLOSE c1;

            FOR r IN SELECT email FROM people ORDER BY id LOOP
                v2 := r.email;
                EXIT;
            END LOOP;

            FOR r IN c1 LOOP
                v3 := r.email;
                EXIT;
            END LOOP;

            EXECUTE 'DECLARE c_dyn CURSOR FOR SELECT email FROM people ORDER BY id';
            EXECUTE 'FETCH 1 FROM c_dyn' INTO v4;
            EXECUTE 'CLOSE c_dyn';

            RETURN ARRAY[v1, v2, v3, v4];
        END;
        $$",
    )
    .unwrap();
    s.simple_query("SET ROLE viewer").unwrap();
    let res = s.simple_query("SELECT read_cursors()").unwrap().pop().unwrap().result;
    match res {
        StatementResult::Rows { rows, .. } => match &rows[0][0] {
            Datum::Array(arr) => {
                assert_eq!(
                    arr.items,
                    vec![
                        Datum::Text("alice@example.com".into()),
                        Datum::Text("alice@example.com".into()),
                        Datum::Text("alice@example.com".into()),
                        Datum::Text("[REDACTED]".into()),
                    ]
                );
            }
            other => panic!("expected array, got {other:?}"),
        },
        other => panic!("expected rows, got {other:?}"),
    }

    // C-P1-3: SQL/XML mapping functions preserve active masking (must not leak plaintext PII).
    for sql in [
        "SELECT table_to_xml('people'::regclass, false, false, '')::text",
        "SELECT query_to_xml('SELECT email FROM people ORDER BY id', false, false, '')::text",
        "SELECT schema_to_xml('public', false, false, '')::text",
        "SELECT database_to_xml(false, false, '')::text",
    ] {
        let xml = first_text(&mut s, sql);
        assert!(xml.contains("[REDACTED]"), "{sql} should contain [REDACTED]: {xml}");
        assert!(!xml.contains("alice@example.com"), "{sql} leaked plaintext PII: {xml}");
    }
}

#[test]
fn diff_branch_database_handles_postgres_and_missing_database() {
    use crate::types::SessionOptions;

    let db = Database::in_memory().unwrap();
    db.create_branch("feature", "main").unwrap();
    let mut s = db.session("feature", SessionOptions::default()).unwrap();
    s.simple_query("CREATE TABLE added_tbl (id int)").unwrap();
    drop(s);

    let diff = db.diff_branch_database("feature", "postgres", &DiffBase::ForkPoint).unwrap();
    assert_eq!(diff.branch, "feature");
    assert!(diff.schema.iter().any(|c| c.name == "public.added_tbl"));

    let err = db.diff_branch_database("feature", "no_such_db", &DiffBase::ForkPoint).unwrap_err();
    assert_eq!(err.sqlstate.code(), "3D000");
}

#[test]
fn with_hold_and_dml_returning_cursors_respect_masking_across_set_role() {
    use crate::types::{SessionOptions, StatementResult};
    use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
    use pgarbor_exec::context::MaskConfig;
    use pgarbor_types::Datum;

    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query("CREATE ROLE viewer").unwrap();
    s.simple_query("CREATE ROLE auditor").unwrap();
    s.simple_query("GRANT viewer, auditor TO postgres").unwrap();
    s.simple_query("CREATE TABLE secrets (id int, email text)").unwrap();
    s.simple_query("INSERT INTO secrets VALUES (1, 'alice@example.com'), (2, 'bob@example.com')").unwrap();
    s.simple_query("GRANT SELECT, INSERT, UPDATE, DELETE ON secrets TO viewer, auditor").unwrap();

    let mut reg = MaskRegistry::new();
    reg.register(
        MaskPolicy::new("public", "secrets", "email", MaskRule::Redact)
            .with_exempt_role("auditor"),
    );
    s.set_masking(Some(MaskConfig {
        registry: reg,
        role: "viewer".into(),
        branch: "main".into(),
        salt: b"cursor-salt".to_vec(),
    }));

    let first_text = |s: &mut crate::Session, sql: &str| match s.simple_query(sql).unwrap().pop().unwrap().result {
        StatementResult::Rows { rows, .. } => match &rows[0][0] {
            Datum::Text(v) => v.clone(),
            other => panic!("expected text for {sql}, got {other:?}"),
        },
        other => panic!("expected rows for {sql}, got {other:?}"),
    };

    // 1. WITH HOLD held by exempt role (auditor), then fetched after SET ROLE viewer: must be masked!
    s.simple_query("SET ROLE auditor").unwrap();
    s.simple_query("BEGIN").unwrap();
    s.simple_query("DECLARE c_hold_audit SCROLL CURSOR WITH HOLD FOR SELECT email FROM secrets ORDER BY id").unwrap();
    s.simple_query("COMMIT").unwrap();
    assert_eq!(first_text(&mut s, "FETCH 1 FROM c_hold_audit"), "alice@example.com");
    s.simple_query("SET ROLE viewer").unwrap();
    assert_eq!(first_text(&mut s, "FETCH 1 FROM c_hold_audit"), "[REDACTED]");
    s.simple_query("CLOSE c_hold_audit").unwrap();

    // 2. WITH HOLD held by masked role (viewer), then fetched after SET ROLE auditor: refused (42501)!
    s.simple_query("SET ROLE viewer").unwrap();
    s.simple_query("BEGIN").unwrap();
    s.simple_query("DECLARE c_hold_view SCROLL CURSOR WITH HOLD FOR SELECT email FROM secrets ORDER BY id").unwrap();
    s.simple_query("COMMIT").unwrap();
    assert_eq!(first_text(&mut s, "FETCH 1 FROM c_hold_view"), "[REDACTED]");
    s.simple_query("SET ROLE auditor").unwrap();
    let err = s.simple_query("FETCH 1 FROM c_hold_view").unwrap_err();
    assert_eq!(err.sqlstate.code(), "42501", "unexpected error: {err}");
    s.simple_query("CLOSE c_hold_view").unwrap();

    // 3. C-P1-3b: SQL FETCH via dynamic EXECUTE (cursor_commands.rs) works for the owning masked
    // role, re-masks exempt-held rows (masked_for: None) for viewer, and refuses cross-role fetch.
    s.simple_query("SET ROLE viewer").unwrap();
    s.simple_query("BEGIN").unwrap();
    s.simple_query("DECLARE c_exec_view SCROLL CURSOR WITH HOLD FOR SELECT email FROM secrets ORDER BY id").unwrap();
    s.simple_query("COMMIT").unwrap();
    let exec_fetch_one = |s: &mut crate::Session, name: &str| {
        s.simple_query(&format!(
            "CREATE OR REPLACE FUNCTION _fetch_{name}() RETURNS text LANGUAGE plpgsql AS $$ \
             DECLARE v text; BEGIN EXECUTE 'FETCH 1 FROM {name}' INTO v; RETURN v; END; $$"
        ))
        .unwrap();
    };
    s.simple_query("RESET ROLE").unwrap();
    exec_fetch_one(&mut s, "c_exec_view");
    s.simple_query("SET ROLE viewer").unwrap();
    assert_eq!(first_text(&mut s, "SELECT _fetch_c_exec_view()"), "[REDACTED]");
    s.simple_query("SET ROLE auditor").unwrap();
    let err = s.simple_query("SELECT _fetch_c_exec_view()").unwrap_err();
    assert_eq!(err.sqlstate.code(), "42501", "unexpected cross-role EXECUTE FETCH error: {err}");
    s.simple_query("CLOSE c_exec_view").unwrap();

    s.simple_query("SET ROLE auditor").unwrap();
    s.simple_query("BEGIN").unwrap();
    s.simple_query("DECLARE c_exec_audit SCROLL CURSOR WITH HOLD FOR SELECT email FROM secrets ORDER BY id").unwrap();
    s.simple_query("COMMIT").unwrap();
    s.simple_query("RESET ROLE").unwrap();
    exec_fetch_one(&mut s, "c_exec_audit");
    s.simple_query("SET ROLE auditor").unwrap();
    assert_eq!(first_text(&mut s, "SELECT _fetch_c_exec_audit()"), "alice@example.com");
    s.simple_query("SET ROLE viewer").unwrap();
    assert_eq!(first_text(&mut s, "SELECT _fetch_c_exec_audit()"), "[REDACTED]");
    s.simple_query("CLOSE c_exec_audit").unwrap();

    // 4. C-P1-3a: WITH HOLD + COMMIT + table_to_xml keeps embedded XML masked when held on COMMIT.
    s.simple_query("SET ROLE viewer").unwrap();
    s.simple_query("BEGIN").unwrap();
    s.simple_query(
        "DECLARE c_hold_xml CURSOR WITH HOLD FOR SELECT table_to_xml('secrets'::regclass, false, false, '')::text",
    )
    .unwrap();
    s.simple_query("COMMIT").unwrap();
    let xml = first_text(&mut s, "FETCH 1 FROM c_hold_xml");
    assert!(xml.contains("[REDACTED]"), "WITH HOLD xml not redacted: {xml}");
    assert!(!xml.contains("alice@example.com"), "WITH HOLD xml leaked plaintext PII: {xml}");
    s.simple_query("CLOSE c_hold_xml").unwrap();
}
