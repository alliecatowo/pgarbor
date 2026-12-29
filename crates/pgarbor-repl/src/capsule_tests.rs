use super::*;

fn sample_event(seq: u64, sql: &str, rows: &[Vec<String>], sqlstate: Option<&str>) -> CapsuleEvent {
    CapsuleEvent {
        seq, ts_unix_ms: 1_700_000_000_000 + seq, session_id: "sess-1".into(),
        branch: "main".into(), sql: sql.into(), params: vec![],
        row_count: rows.len() as u64, sqlstate: sqlstate.map(str::to_string),
        duration_us: 42, sha256_rows: hash_rows(rows),
    }
}

#[test]
fn capsule_jsonl_roundtrip_and_escaping() {
    let mut buf = Vec::new();
    let mut writer = CapsuleWriter::new(&mut buf, false);
    let rows = vec![vec!["line1\nline2".into(), "quote\"here".into()]];
    let mut ev1 = sample_event(0, "SELECT 'a\\b', \"c\td\";", &rows, None);
    ev1.params = vec!["p1".into(), "p\n2".into()];
    let ev2 = sample_event(0, "INSERT INTO x VALUES (1)", &[], Some("23505"));
    let w1 = writer.record_event(ev1).unwrap();
    let w2 = writer.record_event(ev2).unwrap();
    writer.flush().unwrap();
    assert_eq!((w1.seq, w2.seq, writer.events_written()), (1, 2, 2));
    assert_eq!(read_capsule(buf.as_slice()).unwrap(), vec![w1, w2]);
}

#[test]
fn capsule_file_roundtrip_and_redaction() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cap.jsonl");
    let mut writer = CapsuleWriter::create(&path, true).unwrap();
    let mut ev = sample_event(
        0,
        "INSERT INTO users(email, ssn, card) VALUES ('alice@example.com', '123-45-6789', '4111-1111-1111-1111')",
        &[], None,
    );
    ev.params = vec!["bob@corp.org".into(), "987-65-4321".into()];
    writer.record_event(ev).unwrap();
    writer.flush().unwrap();
    let events = read_capsule_file(&path).unwrap();
    assert_eq!(events.len(), 1);
    assert!(events[0].sql.contains("[REDACTED_EMAIL]") && events[0].sql.contains("[REDACTED_SECRET]"));
    assert!(events[0].sql.contains("[REDACTED_CC]") && !events[0].sql.contains("alice@example.com") && !events[0].sql.contains("123-45-6789"));
    assert_eq!(events[0].params, vec!["[REDACTED_EMAIL]", "[REDACTED_SSN]"]);
}

#[test]
fn redact_preserves_sql_structure_and_masks_secrets() {
    let sql = "ALTER ROLE app WITH PASSWORD 'supersecret'; -- keep 'a@b.co'\n\
               UPDATE cfg SET api_token = 'tok_123456', email = 'user.name+1@sub.domain.io', \
               note = 'SSN 123-45-6789 card 4111 2222 3333 4444', code = 'abc''def' \
               WHERE id = 42 AND \"secret_col\" = $$top-secret$$";
    let r = redact_sql_literals(sql);
    assert!(r.contains("WITH PASSWORD '[REDACTED_SECRET]';") && r.contains("-- keep 'a@b.co'"));
    assert!(r.contains("SET api_token = '[REDACTED_SECRET]'") && r.contains("email = '[REDACTED_EMAIL]'"));
    assert!(r.contains("note = 'SSN [REDACTED_SSN] card [REDACTED_CC]'") && r.contains("code = 'abc''def'"));
    assert!(r.contains("WHERE id = 42") && r.contains("\"secret_col\" = $$[REDACTED_SECRET]$$"));
    assert!(!r.contains("supersecret") && !r.contains("tok_123456") && !r.contains("top-secret"));
}

#[test]
fn redact_escape_string_and_non_pii_numbers() {
    let r = redact_sql_literals("SELECT E'email=\\'' || 'test@example.com', 123-45-6789, 'order-12345'");
    assert!(r.contains("'[REDACTED_EMAIL]'") && r.contains("123-45-6789") && r.contains("'order-12345'"));
}

#[test]
fn replay_capsule_order_and_divergence_detection() {
    let (r1, r2) = (vec![vec!["ok".into()]], vec![vec!["a".into()], vec!["b".into()]]);
    let events = vec![
        sample_event(1, "SELECT 1", &r1, None),
        sample_event(2, "SELECT 2", &r2, None),
        sample_event(3, "SELECT 3", &[], Some("22012")),
        sample_event(4, "SELECT 4", &r1, None),
    ];
    let mut seen = Vec::new();
    let report = replay_capsule(&events, |ev| {
        seen.push(ev.seq);
        match ev.seq {
            1 => ReplayOutcome { row_count: 1, sqlstate: None, sha256_rows: hash_rows(&r1) },
            2 => ReplayOutcome { row_count: 1, sqlstate: None, sha256_rows: hash_rows(&r1) },
            3 => ReplayOutcome { row_count: 0, sqlstate: Some("42601".into()), sha256_rows: hash_rows(&[]) },
            _ => ReplayOutcome { row_count: 1, sqlstate: None, sha256_rows: hash_rows(&[vec!["x".into()]]) },
        }
    });
    assert_eq!(seen, vec![1, 2, 3, 4]);
    assert_eq!((report.total, report.matched), (4, 1));
    assert_eq!((report.sqlstate_mismatches, report.row_count_mismatches, report.hash_mismatches), (1, 1, 2));
    assert!(!report.is_clean());
    let json = report.to_json();
    assert!(json.contains("\"sqlstate_mismatches\":1") && json.contains("\"hash_mismatches\":2"));
}

#[test]
fn hash_rows_is_length_prefixed() {
    assert_ne!(hash_rows(&[vec!["ab".into(), "c".into()]]), hash_rows(&[vec!["a".into(), "bc".into()]]));
}

#[test]
fn redact_extended_patterns_surrogates_and_line_cap() {
    let mut ev = sample_event(1, "INSERT INTO u (name, password) VALUES ('a', $1)", &[], None);
    ev.params = vec!["s3cr3t!".into()];
    assert_eq!(ev.redacted().params, vec!["[REDACTED_SECRET]"]);
    assert!(redact_sql_literals("INSERT INTO u (id, password) VALUES (1, 'hunter2')").contains("'[REDACTED_SECRET]'"));
    assert!(redact_sql_literals("SELECT set_config('app.api_key', 'k999', true)").contains("'[REDACTED_SECRET]'"));
    assert!(redact_sql_literals("SELECT set_config($$app.api_key$$, $$k999$$, true)").contains("$$[REDACTED_SECRET]$$"));
    assert!(redact_sql_literals("SELECT set_config(dynamic_key, 'keep_val', true)").contains("'keep_val'"));
    assert!(redact_sql_literals("SELECT set_config('app.api_key', other_col, 'keep_flag')").contains("'keep_flag'"));
    assert!(redact_sql_literals("UPDATE u SET (name, password) = ('alice', 'alice@example.com-pw')").contains("('alice', '[REDACTED_SECRET]')"));
    assert!(redact_sql_literals("UPDATE u SET password = 'alice@example.com-pw'").contains("'[REDACTED_SECRET]'"));
    assert!(redact_sql_literals("SELECT * FROM u WHERE lower(password) = 'abc'").contains("'[REDACTED_SECRET]'"));
    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("secret.jsonl");
        drop(CapsuleWriter::create(&p, true).unwrap());
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o077, 0);
    }
    assert!(redact_pii_text("order-123-45-6789").contains("[REDACTED_SSN]"));
    assert_eq!(CapsuleEvent::from_json_line(&sample_event(1, "\u{1F600}", &[], None).to_json_line().replace('\u{1F600}', "\\uD83D\\uDE00")).unwrap().sql, "\u{1F600}");
    let big = vec![b'x'; MAX_CAPSULE_LINE_LEN + 100];
    assert_eq!(read_capsule(big.as_slice()).unwrap_err().sqlstate, SqlState::PROGRAM_LIMIT_EXCEEDED);
}

#[test]
fn redact_insert_select_kv_builders_and_wrap_funcs() {
    let r = redact_sql_literals("INSERT INTO u (id, password) SELECT 1, 'hunter2' FROM src WHERE note = 'keep'");
    assert!(r.contains("SELECT 1, '[REDACTED_SECRET]'") && r.contains("note = 'keep'"), "r={r}");
    let r2 = redact_sql_literals("INSERT INTO u (id, password) SELECT 1, 'pw1' UNION ALL SELECT 2, 'pw2'");
    assert!(!r2.contains("pw1") && !r2.contains("pw2"), "r2={r2}");
    let r3 = redact_sql_literals("INSERT INTO u (id, password) SELECT 1, 'pw1' FROM (SELECT 'keep_inner') s");
    assert!(!r3.contains("pw1") && r3.contains("'keep_inner'"), "r3={r3}");

    let jb = redact_sql_literals("SELECT json_build_object('password', 's1', 'name', 'alice'), jsonb_build_object('api_key', 'sk-99', 'ok', 'yes')");
    assert!(jb.contains("'password', '[REDACTED_SECRET]'") && jb.contains("'name', 'alice'"), "jb={jb}");
    assert!(jb.contains("'api_key', '[REDACTED_SECRET]'") && jb.contains("'ok', 'yes'"), "jb={jb}");
    let nested = redact_sql_literals("SELECT json_build_object('user', jsonb_build_object('token', 'tok_x', 'role', 'viewer'))");
    assert!(!nested.contains("tok_x") && nested.contains("'role', 'viewer'"), "nested={nested}");
    let hs = redact_sql_literals("SELECT hstore('password', 'hs_pw'), hstore('color', 'blue')");
    assert!(!hs.contains("hs_pw") && hs.contains("'color', 'blue'"), "hs={hs}");
    let arrow = redact_sql_literals("SELECT 'password' => 'arr_pw', 'label' => 'ok'");
    assert!(!arrow.contains("arr_pw") && arrow.contains("'label' => 'ok'"), "arrow={arrow}");

    for sql in [
        "SELECT * FROM u WHERE password = crypt('hunter2', gen_salt('bf'))",
        "SELECT * FROM u WHERE password = concat('sk_', 'secret99')",
        "SELECT * FROM u WHERE token = encode('tok_raw', 'base64')",
        "SELECT * FROM u WHERE token = decode('dG9r', 'base64')",
    ] {
        let out = redact_sql_literals(sql);
        assert!(!out.contains("hunter2") && !out.contains("secret99") && !out.contains("tok_raw") && !out.contains("dG9r"), "sql={sql} out={out}");
    }
}

#[test]
fn redact_set_config_parens_connection_do_update_subquery_and_unicode() {
    let sc = redact_sql_literals("SELECT set_config(('app.api_key'), 'k999', true)");
    assert!(!sc.contains("k999") && sc.contains("[REDACTED_SECRET]"), "sc={sc}");
    let sc2 = redact_sql_literals("SELECT set_config((('app.token')), ('t888'), 'keep_flag')");
    assert!(!sc2.contains("t888") && sc2.contains("'keep_flag'"), "sc2={sc2}");

    let conn = redact_sql_literals("CREATE SUBSCRIPTION s CONNECTION 'postgres://user:pass@db/app' PUBLICATION p");
    assert!(!conn.contains("user:pass") && conn.contains("CONNECTION '[REDACTED_SECRET]'"), "conn={conn}");

    let do_blk = redact_sql_literals("DO $$ BEGIN EXECUTE 'ALTER ROLE app WITH PASSWORD ''dyn_pw'''; END $$;");
    assert!(!do_blk.contains("dyn_pw") && do_blk.contains("[REDACTED_SECRET]"), "do_blk={do_blk}");
    let do_sc = redact_sql_literals("DO $b$ BEGIN PERFORM set_config('app.secret', 'do_sec', true); END $b$;");
    assert!(!do_sc.contains("do_sec") && do_sc.contains("[REDACTED_SECRET]"), "do_sc={do_sc}");

    let upd = redact_sql_literals("UPDATE u SET password = (SELECT 'sub_pw' FROM t WHERE note = 'keep_note'), email = 'a@b.com'");
    assert!(!upd.contains("sub_pw") && upd.contains("keep_note") && upd.contains("[REDACTED_EMAIL]"), "upd={upd}");
    let upd2 = redact_sql_literals("UPDATE u SET a = (SELECT 'keep_a'), password = 'pw_after'");
    assert!(upd2.contains("'keep_a'") && !upd2.contains("pw_after"), "upd2={upd2}");

    let uni = redact_sql_literals("SELECT U&'alice\\0040example.com', U&'bob!0040corp.org' UESCAPE '!'");
    assert!(!uni.contains("alice") && !uni.contains("bob") && uni.contains("[REDACTED_EMAIL]"), "uni={uni}");
    let uni_key = redact_sql_literals("SELECT set_config(U&'app.api_\\006bey', 'ukey_secret', true)");
    assert!(!uni_key.contains("ukey_secret") && uni_key.contains("[REDACTED_SECRET]"), "uni_key={uni_key}");
}

#[test]
fn redact_wave46_all_five_bypasses() {
    // 1. secret_fn_depths active_secret (COALESCE, pgp_sym_encrypt, concat_ws)
    for sql in [
        "UPDATE u SET password = COALESCE(NULL, 'hunter2'), note = 'keep'",
        "UPDATE u SET secret = pgp_sym_encrypt(body, 'enc_key_9'), note = 'keep'",
        "UPDATE u SET token = concat_ws('-', prefix, 'tok_pw'), note = 'keep'",
        "SELECT * FROM u WHERE password = COALESCE(NULL, 'hunter2') AND note = 'keep'",
    ] {
        let out = redact_sql_literals(sql);
        assert!(out.contains("[REDACTED_SECRET]") && out.contains("note = 'keep'"), "sql={sql} out={out}");
        assert!(!out.contains("hunter2") && !out.contains("enc_key_9") && !out.contains("tok_pw"), "sql={sql} out={out}");
    }

    // 2. Full PG E'...' escape decoding (hex, octal, \u, \U, \\, \', \b\f\n\r\t)
    let e_pii = redact_sql_literals(r"SELECT E'alice\x40example.com', E'bob\100corp.org', E'carol\u0040test.io', E'dave\U00000040foo.net'");
    assert!(!e_pii.contains("alice") && !e_pii.contains("bob") && !e_pii.contains("carol") && !e_pii.contains("dave"), "e_pii={e_pii}");
    assert_eq!(e_pii.matches("[REDACTED_EMAIL]").count(), 4, "e_pii={e_pii}");
    let e_key = redact_sql_literals(r"SELECT set_config(E'app.api_\x6bey', 'ekey_sec', true), set_config(E'app.pass\167ord', 'eoct_sec', true)");
    assert!(!e_key.contains("ekey_sec") && !e_key.contains("eoct_sec"), "e_key={e_key}");
    let e_dyn = redact_sql_literals(r"EXECUTE E'ALTER ROLE app WITH PASSWORD \x27e_dyn_pw\x27'");
    assert!(!e_dyn.contains("e_dyn_pw") && e_dyn.contains("[REDACTED_SECRET]"), "e_dyn={e_dyn}");
    let e_misc = unescape_e_str(r"a\b\f\n\r\t\\\'z\xC3\xA9\uD83D\uDE00\U0001F601");
    assert_eq!(e_misc, "a\u{08}\u{0C}\n\r\t\\'zé\u{1F600}\u{1F601}");

    // 3. Double-quoted identifier dispatch + U&"..." Unicode-escaped identifiers
    let dq1 = redact_sql_literals(r#"SELECT "set_config"('app.api_key', 'dq_sec', true)"#);
    assert!(!dq1.contains("dq_sec") && dq1.contains("[REDACTED_SECRET]"), "dq1={dq1}");
    let dq2 = redact_sql_literals(r#"SELECT "jsonb_build_object"('password', 'dq_jb', 'name', 'alice')"#);
    assert!(!dq2.contains("dq_jb") && dq2.contains("'name', 'alice'"), "dq2={dq2}");
    let dq3 = redact_sql_literals(r#"UPDATE u SET "password" = "coalesce"(NULL, 'dq_wrap')"#);
    assert!(!dq3.contains("dq_wrap") && dq3.contains("[REDACTED_SECRET]"), "dq3={dq3}");
    let uq1 = redact_sql_literals(r#"SELECT U&"\0073et_config"('app.token', 'uq_sec', true)"#);
    assert!(!uq1.contains("uq_sec") && uq1.contains("[REDACTED_SECRET]"), "uq1={uq1}");
    let uq2 = redact_sql_literals(r#"UPDATE u SET U&"pass!0077ord" UESCAPE '!' = 'uq_pw'"#);
    assert!(!uq2.contains("uq_pw") && uq2.contains("[REDACTED_SECRET]"), "uq2={uq2}");

    // 4. JSONB arrow operators (->, ->>, #>, #>>) + kv_frames parens/sticky key_is_secret
    for sql in [
        "SELECT * FROM u WHERE payload->>'password' = 'arr_pw1' AND note = 'keep'",
        "SELECT * FROM u WHERE payload->'auth' = 'arr_pw2'",
        "SELECT * FROM u WHERE payload#>>'{user,api_key}' = 'arr_pw3'",
        "SELECT * FROM u WHERE payload#>'{creds,token}' = 'arr_pw4'",
        "SELECT jsonb_build_object(('password'), 'kv_paren_pw', 'name', 'alice')",
        "SELECT jsonb_build_object('password' || '_hash', 'kv_concat_pw', 'name', 'alice')",
    ] {
        let out = redact_sql_literals(sql);
        assert!(out.contains("[REDACTED_SECRET]"), "sql={sql} out={out}");
        for leak in ["arr_pw1", "arr_pw2", "arr_pw3", "arr_pw4", "kv_paren_pw", "kv_concat_pw"] {
            assert!(!out.contains(leak), "leaked {leak} in sql={sql} out={out}");
        }
        if sql.contains("'keep'") { assert!(out.contains("note = 'keep'"), "sql={sql} out={out}"); }
        if sql.contains("'alice'") { assert!(out.contains("'name', 'alice'"), "sql={sql} out={out}"); }
    }
    let arrow_safe = redact_sql_literals("SELECT * FROM u WHERE payload->'auth'->>'name' = 'alice'");
    assert!(arrow_safe.contains("'alice'"), "arrow_safe={arrow_safe}");

    // 5. CASE ... END secret RHS + ON CONFLICT DO UPDATE / DO NOTHING clearing saw_do
    let c1 = redact_sql_literals("UPDATE u SET password = CASE WHEN active THEN 'pw1' ELSE 'pw2' END, note = 'keep'");
    assert!(!c1.contains("pw1") && !c1.contains("pw2") && c1.contains("note = 'keep'"), "c1={c1}");
    let c2 = redact_sql_literals("SELECT * FROM u WHERE password = CASE WHEN role = 'admin' THEN 'pw3' ELSE 'pw4' END");
    assert!(c2.contains("role = 'admin'") && !c2.contains("pw3") && !c2.contains("pw4"), "c2={c2}");
    let c3 = redact_sql_literals("SELECT CASE WHEN password = 'pw5' THEN 'yes' ELSE 'no' END");
    assert!(!c3.contains("pw5") && c3.contains("'yes'") && c3.contains("'no'"), "c3={c3}");
    let oc1 = redact_sql_literals("INSERT INTO u (id, note) VALUES (1, 'a') ON CONFLICT (id) DO UPDATE SET note = 'SELECT email=bob@example.com'");
    assert!(oc1.contains("SELECT email=[REDACTED_EMAIL]"), "oc1={oc1}");
    let oc2 = redact_sql_literals("INSERT INTO u (id, password) VALUES (1, 'p1') ON CONFLICT (id) DO UPDATE SET password = 'p2'");
    assert!(!oc2.contains("p1") && !oc2.contains("p2"), "oc2={oc2}");
    let oc3 = redact_sql_literals("INSERT INTO u (id) VALUES (1) ON CONFLICT DO NOTHING\nSELECT 'literal_not_sql'");
    assert!(oc3.contains("'literal_not_sql'"), "oc3={oc3}");
}

#[test]
fn redact_rule_do_instead_also_and_unicode_hex_guard() {
    // CREATE RULE ... DO INSTEAD with secret dollar-quoted literal must redact unconditionally.
    let rule_instead = redact_sql_literals(
        "CREATE RULE r1 AS ON INSERT TO t DO INSTEAD UPDATE t SET password = $$rule_secret$$",
    );
    assert!(!rule_instead.contains("rule_secret") && rule_instead.contains("$$[REDACTED_SECRET]$$"), "rule_instead={rule_instead}");

    let rule_instead_direct = redact_sql_literals(
        "CREATE RULE r2 AS ON INSERT TO t DO INSTEAD SELECT set_config('app.api_key', 'nested_sec', true)",
    );
    assert!(!rule_instead_direct.contains("nested_sec") && rule_instead_direct.contains("[REDACTED_SECRET]"), "rule_instead_direct={rule_instead_direct}");

    // Even if saw_do immediately precedes a dollar-quoted literal in an active secret context,
    // `active` wins and masks the entire literal unconditionally.
    let active_do_dollar = redact_sql_literals(
        "INSERT INTO u (id, password) VALUES (1, DO $$active_wins$$)",
    );
    assert!(!active_do_dollar.contains("active_wins") && active_do_dollar.contains("$$[REDACTED_SECRET]$$"), "active_do_dollar={active_do_dollar}");

    // CREATE RULE ... DO ALSO SELECT set_config(...) must clear saw_do so the key arg is tracked.
    let rule_also = redact_sql_literals(
        "CREATE RULE r3 AS ON INSERT TO t DO ALSO SELECT set_config('app.api_key', 'also_secret', true)",
    );
    assert!(!rule_also.contains("also_secret") && rule_also.contains("[REDACTED_SECRET]"), "rule_also={rule_also}");

    // CREATE RULE ... DO DELETE ... $$secret$$ must clear saw_do before hitting the secret RHS.
    let rule_del = redact_sql_literals(
        "CREATE RULE r4 AS ON INSERT TO t DO DELETE FROM t WHERE token = $$del_secret$$",
    );
    assert!(!rule_del.contains("del_secret") && rule_del.contains("$$[REDACTED_SECRET]$$"), "rule_del={rule_del}");

    // Valid DO LANGUAGE plpgsql $$...$$ still recursively redacts its body.
    let do_lang = redact_sql_literals(
        "DO LANGUAGE plpgsql $$ BEGIN PERFORM set_config('app.secret', 'lang_sec', true); END $$;",
    );
    assert!(!do_lang.contains("lang_sec") && do_lang.contains("[REDACTED_SECRET]"), "do_lang={do_lang}");

    // CREATE TRIGGER ... EXECUTE FUNCTION must clear saw_execute.
    let trig = redact_sql_literals(
        "CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION set_config('app.api_key', 'trig_sec', true)",
    );
    assert!(!trig.contains("trig_sec") && trig.contains("[REDACTED_SECRET]"), "trig={trig}");

    // Signed hex escape like U&'\+041' must NOT be accepted by decode_pg_unicode_escapes.
    assert_eq!(decode_pg_unicode_escapes("\\+041", '\\'), "\\+041");
    assert_eq!(decode_pg_unicode_escapes("\\+000041", '\\'), "A");
}

#[test]
fn redact_wave48_execute_dynamic_function_bodies_and_depth_cap() {
    // 1. Dynamic EXECUTE format(...) — both keyword in format string and secret key in arg.
    let fmt1 = redact_sql_literals("EXECUTE format('ALTER ROLE %I WITH PASSWORD %L', 'app', 'fmt_secret_1');");
    assert!(!fmt1.contains("fmt_secret_1") && fmt1.contains("[REDACTED_SECRET]"), "fmt1={fmt1}");
    let fmt2 = redact_sql_literals("EXECUTE format('SELECT set_config(%L, %L, true)', 'app.api_key', 'fmt_secret_2');");
    assert!(!fmt2.contains("fmt_secret_2") && fmt2.contains("[REDACTED_SECRET]"), "fmt2={fmt2}");
    let fmt3 = redact_sql_literals("EXECUTE format('INSERT INTO u (id, %I) VALUES (1, %L)', 'password', 'fmt_secret_3');");
    assert!(!fmt3.contains("fmt_secret_3") && fmt3.contains("[REDACTED_SECRET]"), "fmt3={fmt3}");
    let fmt_ok = redact_sql_literals("EXECUTE format('SELECT * FROM u WHERE note = %L', 'alice@example.com');");
    assert!(fmt_ok.contains("[REDACTED_EMAIL]") && !fmt_ok.contains("alice@example.com"), "fmt_ok={fmt_ok}");

    // 2. Dynamic EXECUTE ... || ... (including quote_literal, split keyword, and USING).
    let cat1 = redact_sql_literals("EXECUTE 'ALTER ROLE app WITH PASSWORD ' || quote_literal('cat_secret_1');");
    assert!(!cat1.contains("cat_secret_1") && cat1.contains("[REDACTED_SECRET]"), "cat1={cat1}");
    let cat2 = redact_sql_literals("EXECUTE 'UPDATE u SET password = ''' || 'cat_secret_2' || '''';");
    assert!(!cat2.contains("cat_secret_2") && cat2.contains("[REDACTED_SECRET]"), "cat2={cat2}");
    let cat3 = redact_sql_literals("EXECUTE 'ALTER ROLE app WITH ' || 'PASS' || 'WORD ' || quote_literal('cat_secret_3');");
    assert!(!cat3.contains("cat_secret_3") && cat3.contains("[REDACTED_SECRET]"), "cat3={cat3}");
    let cat4 = redact_sql_literals("EXECUTE 'SELECT set_config(' || quote_literal('app.token') || ', ' || quote_literal('cat_secret_4') || ', true)';");
    assert!(!cat4.contains("cat_secret_4") && cat4.contains("[REDACTED_SECRET]"), "cat4={cat4}");
    let exec_using = redact_sql_literals("EXECUTE 'ALTER ROLE app WITH PASSWORD $1' USING 'using_secret_5';");
    assert!(!exec_using.contains("using_secret_5") && exec_using.contains("[REDACTED_SECRET]"), "exec_using={exec_using}");

    // Subsequent statement after `;` must not remain stuck in dynamic EXECUTE redaction.
    let after = redact_sql_literals("EXECUTE format('ALTER ROLE %I WITH PASSWORD %L', 'app', 'pw_a'); SELECT 'keep_after';");
    assert!(!after.contains("pw_a") && after.contains("'keep_after'"), "after={after}");

    // 3. EXECUTE (...) preserving saw_execute across `(`.
    let par1 = redact_sql_literals("EXECUTE ('ALTER ROLE app WITH PASSWORD ''paren_secret_1''');");
    assert!(!par1.contains("paren_secret_1") && par1.contains("[REDACTED_SECRET]"), "par1={par1}");
    let par2 = redact_sql_literals("EXECUTE (($$ALTER ROLE app WITH PASSWORD 'paren_secret_2'$$));");
    assert!(!par2.contains("paren_secret_2") && par2.contains("[REDACTED_SECRET]"), "par2={par2}");
    let par3 = redact_sql_literals("EXECUTE (format('ALTER ROLE %I WITH PASSWORD %L', 'app', 'paren_secret_3'));");
    assert!(!par3.contains("paren_secret_3") && par3.contains("[REDACTED_SECRET]"), "par3={par3}");
    let par4 = redact_sql_literals("EXECUTE (SELECT 'ALTER ROLE app WITH PASSWORD ''paren_secret_4''');");
    assert!(!par4.contains("paren_secret_4") && par4.contains("[REDACTED_SECRET]"), "par4={par4}");

    // 4. CREATE [OR REPLACE] FUNCTION|PROCEDURE ... AS <str|$tag$> bodies.
    let fn1 = redact_sql_literals(
        "CREATE FUNCTION f() RETURNS void AS $$ BEGIN PERFORM set_config('app.api_key', 'fn_secret_1', true); END; $$ LANGUAGE plpgsql;",
    );
    assert!(!fn1.contains("fn_secret_1") && fn1.contains("[REDACTED_SECRET]"), "fn1={fn1}");
    let fn2 = redact_sql_literals(
        "CREATE OR REPLACE FUNCTION f(x text) RETURNS void LANGUAGE plpgsql AS $body$ BEGIN EXECUTE 'ALTER ROLE app WITH PASSWORD ''fn_secret_2'''; END; $body$;",
    );
    assert!(!fn2.contains("fn_secret_2") && fn2.contains("[REDACTED_SECRET]"), "fn2={fn2}");
    let proc1 = redact_sql_literals(
        "CREATE OR REPLACE PROCEDURE p() LANGUAGE plpgsql AS 'BEGIN ALTER ROLE app WITH PASSWORD ''proc_secret_3''; END;';",
    );
    assert!(!proc1.contains("proc_secret_3") && proc1.contains("[REDACTED_SECRET]"), "proc1={proc1}");

    // Non-function CREATE ... AS statements must not be treated as function bodies.
    let view_ok = redact_sql_literals("CREATE VIEW v AS SELECT 'keep_view' AS note;");
    assert!(view_ok.contains("'keep_view'"), "view_ok={view_ok}");

    // 5. Fail closed with "[REDACTED_SECRET]" when depth >= MAX_REDACT_DEPTH.
    let mut nested = "ALTER ROLE app WITH PASSWORD 'deep_secret'".to_string();
    for lvl in 0..=MAX_REDACT_DEPTH {
        let tag = format!("$d{lvl}$");
        nested = format!("DO {tag} {nested} {tag};");
    }
    let deep = redact_sql_literals(&nested);
    assert!(!deep.contains("deep_secret") && deep.contains("[REDACTED_SECRET]"), "deep={deep}");
    assert_eq!(redact_sql_depth("SELECT 'should_not_leak'", MAX_REDACT_DEPTH).0, "[REDACTED_SECRET]");
}

#[test]
fn redact_wave49_split_keyword_and_schema_qualified_execute() {
    // A-P1-6a: split-keyword dynamic EXECUTE (single-quoted and dollar-quoted)
    let sq_split = redact_sql_literals("EXECUTE 'ALTER ROLE app WITH PASS' || 'WORD ''leak_me''';");
    assert!(!sq_split.contains("leak_me") && sq_split.contains("[REDACTED_SECRET]"), "sq_split={sq_split}");

    let dq_split = redact_sql_literals("EXECUTE $$ALTER ROLE app WITH PASS$$ || $$WORD 'leak_me_dq'$$;");
    assert!(!dq_split.contains("leak_me_dq") && dq_split.contains("[REDACTED_SECRET]"), "dq_split={dq_split}");

    let mix_split = redact_sql_literals("EXECUTE 'ALTER ROLE app WITH PASS' || $$WORD 'leak_me_mix'$$; SELECT 'keep_after';");
    assert!(!mix_split.contains("leak_me_mix") && mix_split.contains("[REDACTED_SECRET]") && mix_split.contains("'keep_after'"), "mix_split={mix_split}");

    // A-P1-6b: schema-qualified EXECUTE pg_catalog.<fn>(...) including quoted forms
    for sql in [
        "EXECUTE pg_catalog.format('ALTER ROLE %I WITH PASSWORD %L', 'app', 'qfmt_secret');",
        "EXECUTE pg_catalog.concat('ALTER ROLE app WITH PASSWORD ', quote_literal('qcat_secret'));",
        "EXECUTE pg_catalog.concat_ws(' ', 'ALTER ROLE app WITH PASSWORD', quote_literal('qws_secret'));",
        "EXECUTE pg_catalog.quote_literal('ALTER ROLE app WITH PASS') || 'WORD ''qlit_secret''';",
        "EXECUTE pg_catalog.quote_nullable('ALTER ROLE app WITH PASS') || 'WORD ''qnull_secret''';",
        r#"EXECUTE "pg_catalog"."format"('ALTER ROLE %I WITH PASSWORD %L', 'app', 'qqfmt_secret');"#,
        r#"EXECUTE "pg_catalog".concat('ALTER ROLE app WITH PASSWORD ', quote_literal('qqcat_secret'));"#,
        r#"EXECUTE pg_catalog."format"('SELECT set_config(%L, %L, true)', 'app.api_key', 'qmixed_secret');"#,
        r#"EXECUTE ("pg_catalog"."format"('ALTER ROLE %I WITH PASSWORD %L', 'app', 'qpar_secret'));"#,
    ] {
        let out = redact_sql_literals(sql);
        for leak in [
            "qfmt_secret", "qcat_secret", "qws_secret", "qlit_secret", "qnull_secret",
            "qqfmt_secret", "qqcat_secret", "qmixed_secret", "qpar_secret",
        ] {
            assert!(!out.contains(leak), "leaked {leak} in sql={sql} out={out}");
        }
        assert!(out.contains("[REDACTED_SECRET]"), "sql={sql} out={out}");
    }

    // Double qualifier must NOT stay in EXECUTE header position.
    let dbl = redact_sql_literals("EXECUTE pg_catalog.pg_catalog.format('ALTER ROLE %I WITH PASSWORD %L', 'app', 'not_exec_dyn');");
    assert!(dbl.contains("'not_exec_dyn'"), "dbl={dbl}");
}

#[test]
fn redact_wave50_exec_dyn_fns_and_cast_using_concat() {
    // A-P1-3: expanded is_exec_dyn_fn coverage (unqualified and schema-qualified)
    for (sql, leak) in [
        ("EXECUTE replace('INSERT INTO u(password) VALUES (''X'')', 'X', 'rep_secret');", "rep_secret"),
        ("EXECUTE translate('INSERT INTO u(password) VALUES (''X'')', 'X', 'trn_secret');", "trn_secret"),
        ("EXECUTE overlay('INSERT INTO u(password) VALUES (''X'')' PLACING 'ovl_secret' FROM 35 FOR 1);", "ovl_secret"),
        ("EXECUTE regexp_replace('INSERT INTO u(password) VALUES (''X'')', 'X', 'rgx_secret');", "rgx_secret"),
        ("EXECUTE chr(65) || 'LTER ROLE app WITH PASSWORD ' || quote_literal('chr_secret');", "chr_secret"),
        ("EXECUTE convert_from(decode('QkxPQg==', 'base64'), 'UTF8') || ' password ' || quote_literal('cvt_secret');", "cvt_secret"),
        ("EXECUTE decode('QkxPQg==', 'base64') || ' password ' || quote_literal('dec_secret');", "dec_secret"),
        ("EXECUTE lpad('ALTER ROLE app WITH PASSWORD ', 40, ' ') || quote_literal('lpad_secret');", "lpad_secret"),
        ("EXECUTE rpad('ALTER ROLE app WITH PASSWORD ', 40, ' ') || quote_literal('rpad_secret');", "rpad_secret"),
        ("EXECUTE repeat(' ', 2) || 'ALTER ROLE app WITH PASSWORD ' || quote_literal('rpt_secret');", "rpt_secret"),
        ("EXECUTE substr('XXALTER ROLE app WITH PASSWORD ', 3) || quote_literal('sub_secret');", "sub_secret"),
        ("EXECUTE substring('XXALTER ROLE app WITH PASSWORD ' FROM 3) || quote_literal('subs_secret');", "subs_secret"),
        ("EXECUTE left('ALTER ROLE app WITH PASSWORD XXX', 29) || quote_literal('left_secret');", "left_secret"),
        ("EXECUTE right('XXXALTER ROLE app WITH PASSWORD ', 29) || quote_literal('right_secret');", "right_secret"),
        ("EXECUTE btrim(' ALTER ROLE app WITH PASSWORD ') || quote_literal('btrim_secret');", "btrim_secret"),
        ("EXECUTE trim(' ALTER ROLE app WITH PASSWORD ') || quote_literal('trim_secret');", "trim_secret"),
        ("EXECUTE lower('ALTER ROLE app WITH PASSWORD ') || quote_literal('lower_secret');", "lower_secret"),
        ("EXECUTE upper('alter role app with password ') || quote_literal('upper_secret');", "upper_secret"),
        ("EXECUTE array_to_string(ARRAY['ALTER ROLE app WITH PASSWORD', quote_literal('arr_secret')], ' ');", "arr_secret"),
        ("EXECUTE string_agg(p, ' ') FROM (VALUES ('ALTER ROLE app WITH PASSWORD'), (quote_literal('agg_secret'))) t(p);", "agg_secret"),
        ("EXECUTE pg_catalog.replace('INSERT INTO u(password) VALUES (''X'')', 'X', 'qrep_secret');", "qrep_secret"),
    ] {
        let out = redact_sql_literals(sql);
        assert!(!out.contains(leak), "leaked {leak} in sql={sql} out={out}");
        assert!(out.contains("[REDACTED_SECRET]"), "sql={sql} out={out}");
    }

    // A-P1-4: preserve just_saw_exec_lit across ::type casts before USING / ||
    for (sql, leak) in [
        ("EXECUTE 'INSERT INTO u(password) VALUES ($1)'::text USING 'hunter2';", "hunter2"),
        ("EXECUTE 'INSERT INTO u(password) VALUES ($1)'::text || quote_literal('hunter2_cat');", "hunter2_cat"),
        ("EXECUTE 'INSERT INTO u(password) VALUES ($1)'::pg_catalog.text USING 'hunter2_pgc';", "hunter2_pgc"),
        ("EXECUTE 'INSERT INTO u(password) VALUES ($1)'::pg_catalog.text || quote_literal('hunter2_pgccat');", "hunter2_pgccat"),
        (r#"EXECUTE 'INSERT INTO u(password) VALUES ($1)'::"pg_catalog"."text" || quote_literal('hunter2_qpgc');"#, "hunter2_qpgc"),
        ("EXECUTE 'INSERT INTO u(password) VALUES ($1)'::varchar(100) USING 'hunter2_vc';", "hunter2_vc"),
        ("EXECUTE 'INSERT INTO u(password) VALUES ($1)'::character varying USING 'hunter2_cv';", "hunter2_cv"),
        ("EXECUTE 'INSERT INTO u(password) VALUES ($1)'::text::pg_catalog.text USING 'hunter2_chain';", "hunter2_chain"),
        ("EXECUTE ('INSERT INTO u(password) VALUES ($1)')::text USING 'hunter2_par';", "hunter2_par"),
        ("EXECUTE 'SELECT '::text || 'password = ' || quote_literal('hunter2_late');", "hunter2_late"),
        ("EXECUTE $$INSERT INTO u(password) VALUES ($1)$$::pg_catalog.text USING 'hunter2_dq';", "hunter2_dq"),
    ] {
        let out = redact_sql_literals(sql);
        assert!(!out.contains(leak), "leaked {leak} in sql={sql} out={out}");
        assert!(out.contains("[REDACTED_SECRET]"), "sql={sql} out={out}");
    }

    // Statement boundary still clears exec cast state, and invalid double-qualified type does not trigger.
    let after = redact_sql_literals("EXECUTE 'INSERT INTO u(password) VALUES ($1)'::text USING 'pw_cast'; SELECT 'keep_after';");
    assert!(!after.contains("pw_cast") && after.contains("'keep_after'"), "after={after}");
    let dbl_ty = redact_sql_literals("EXECUTE 'INSERT INTO u(password) VALUES ($1)'::pg_catalog.pg_catalog.text USING 'not_cast';");
    assert!(dbl_ty.contains("'not_cast'"), "dbl_ty={dbl_ty}");
}

#[test]
fn redact_wave51_sql_standard_cast_in_execute() {
    // A-P2-4: preserve just_saw_exec_lit across SQL-standard CAST('...' AS <type>) before USING / || / ::
    for (sql, leak) in [
        ("EXECUTE CAST('INSERT INTO u(password) VALUES ($1)' AS text) USING 'cast_pw1';", "cast_pw1"),
        ("EXECUTE CAST('INSERT INTO u(password) VALUES ($1)' AS text) || quote_literal('cast_pw2');", "cast_pw2"),
        ("EXECUTE CAST('INSERT INTO u(password) VALUES ($1)' AS pg_catalog.text) USING 'cast_pw3';", "cast_pw3"),
        (r#"EXECUTE CAST('INSERT INTO u(password) VALUES ($1)' AS "pg_catalog"."text") || quote_literal('cast_pw4');"#, "cast_pw4"),
        ("EXECUTE CAST('INSERT INTO u(password) VALUES ($1)' AS varchar(100)) USING 'cast_pw5';", "cast_pw5"),
        ("EXECUTE CAST('INSERT INTO u(password) VALUES ($1)' AS character varying) USING 'cast_pw6';", "cast_pw6"),
        ("EXECUTE CAST('INSERT INTO u(password) VALUES ($1)' AS character varying(255)) USING 'cast_pw7';", "cast_pw7"),
        ("EXECUTE CAST($$INSERT INTO u(password) VALUES ($1)$$ AS text) USING 'cast_pw8';", "cast_pw8"),
        ("EXECUTE CAST(CAST('INSERT INTO u(password) VALUES ($1)' AS text) AS pg_catalog.text) USING 'cast_pw9';", "cast_pw9"),
        ("EXECUTE CAST('INSERT INTO u(password) VALUES ($1)' AS text)::text USING 'cast_pw10';", "cast_pw10"),
        ("EXECUTE (CAST('INSERT INTO u(password) VALUES ($1)' AS text)) USING 'cast_pw11';", "cast_pw11"),
        ("EXECUTE CAST('SELECT ' AS text) || 'password = ' || quote_literal('cast_pw12');", "cast_pw12"),
    ] {
        let out = redact_sql_literals(sql);
        assert!(!out.contains(leak), "leaked {leak} in sql={sql} out={out}");
        assert!(out.contains("[REDACTED_SECRET]"), "sql={sql} out={out}");
    }

    // Statement boundary clears state, non-secret EXECUTE CAST keeps USING arg, and double-qualified type does not trigger.
    let after = redact_sql_literals("EXECUTE CAST('INSERT INTO u(password) VALUES ($1)' AS text) USING 'pw_std'; SELECT 'keep_after';");
    assert!(!after.contains("pw_std") && after.contains("'keep_after'"), "after={after}");
    let safe = redact_sql_literals("EXECUTE CAST('SELECT * FROM u WHERE note = $1' AS text) USING 'keep_note';");
    assert!(safe.contains("'keep_note'"), "safe={safe}");
    let dbl_ty = redact_sql_literals("EXECUTE CAST('INSERT INTO u(password) VALUES ($1)' AS pg_catalog.pg_catalog.text) USING 'not_std_cast';");
    assert!(dbl_ty.contains("'not_std_cast'"), "dbl_ty={dbl_ty}");
    let non_exec = redact_sql_literals("SELECT CAST('keep_select_cast' AS text);");
    assert!(non_exec.contains("'keep_select_cast'"), "non_exec={non_exec}");
}
