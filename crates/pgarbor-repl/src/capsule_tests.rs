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
