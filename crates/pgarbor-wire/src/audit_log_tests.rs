use super::*;

fn sample_event(name: &str, detail: &str) -> AuditEvent {
    AuditEvent {
        event: name.into(),
        user: "postgres".into(),
        database: "postgres".into(),
        branch: "main".into(),
        client: "127.0.0.1:54321".into(),
        detail: detail.into(),
    }
}

#[test]
fn chain_creation_permissions_and_restart_resume() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("audit.jsonl");

    {
        let log = AuditLog::open(&path).expect("open fresh");
        let r1 = log
            .append_at(1000, sample_event("server_start", "pid=10\n\"quoted\"\\é"))
            .expect("append 1");
        assert_eq!(r1.seq, 1);
        assert_eq!(r1.prev_hash, GENESIS_PREV_HASH);
        let r2 = log
            .append_at(1001, sample_event("auth_ok", "method=scram"))
            .expect("append 2");
        assert_eq!(r2.seq, 2);
        assert_eq!(r2.prev_hash, r1.hash);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let r3 = {
        let log = AuditLog::open(&path).expect("reopen");
        log.append_at(1002, sample_event("server_stop", "signal=15"))
            .expect("append 3")
    };
    assert_eq!(r3.seq, 3);

    let report = verify_chain(&path).expect("verify");
    assert!(report.valid, "{report:?}");
    assert_eq!(report.records, 3);
    assert_eq!(report.first_seq, Some(1));
    assert_eq!(report.last_seq, Some(3));
    assert_eq!(report.head_hash, r3.hash);
}

#[test]
fn verify_chain_detects_edit_delete_reorder_insert_and_truncate() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("audit.jsonl");
    let log = AuditLog::open(&path).expect("open");
    log.append_at(100, sample_event("e1", "d1")).expect("r1");
    log.append_at(200, sample_event("e2", "d2")).expect("r2");
    log.append_at(300, sample_event("e3", "d3")).expect("r3");
    let orig = std::fs::read_to_string(&path).expect("read");
    let lines: Vec<&str> = orig.lines().collect();
    assert_eq!(lines.len(), 3);

    // Edit middle record.
    let edited = orig.replace("d2", "dx");
    std::fs::write(&path, edited).expect("write edited");
    assert!(!verify_chain(&path).expect("verify edited").valid);
    assert!(AuditLog::open(&path).is_err(), "refuse resuming tampered log");

    // Delete middle record.
    let deleted = format!("{}\n{}\n", lines[0], lines[2]);
    std::fs::write(&path, deleted).expect("write deleted");
    assert!(!verify_chain(&path).expect("verify deleted").valid);

    // Delete first record.
    let deleted_first = format!("{}\n{}\n", lines[1], lines[2]);
    std::fs::write(&path, deleted_first).expect("write deleted first");
    assert!(!verify_chain(&path).expect("verify deleted first").valid);

    // Reorder records.
    let reordered = format!("{}\n{}\n{}\n", lines[0], lines[2], lines[1]);
    std::fs::write(&path, reordered).expect("write reordered");
    assert!(!verify_chain(&path).expect("verify reordered").valid);

    // Duplicate/insert record.
    let inserted = format!("{}\n{}\n{}\n{}\n", lines[0], lines[1], lines[1], lines[2]);
    std::fs::write(&path, inserted).expect("write inserted");
    assert!(!verify_chain(&path).expect("verify inserted").valid);

    // Truncate trailing bytes.
    let truncated = &orig[..orig.len() - 5];
    std::fs::write(&path, truncated).expect("write truncated");
    assert!(!verify_chain(&path).expect("verify truncated").valid);

    // Missing trailing newline only.
    std::fs::write(&path, orig.trim_end_matches('\n')).expect("write no nl");
    assert!(!verify_chain(&path).expect("verify no nl").valid);
}

#[test]
fn verify_chain_rejects_oversized_line_and_append_checks_seq_overflow() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("big.jsonl");
    let oversized = "x".repeat(MAX_LINE_BYTES + 16);
    std::fs::write(&path, format!("{oversized}\n")).expect("write big");
    let report = verify_chain(&path).expect("verify big");
    assert!(!report.valid);
    assert!(report.error.as_deref().unwrap_or("").contains("byte limit"));

    let ovf_path = dir.path().join("ovf.jsonl");
    let log = AuditLog::open(&ovf_path).expect("open ovf");
    log.inner.lock().unwrap().next_seq = u64::MAX;
    assert!(log.append_at(1, sample_event("e", "d")).is_err());
    assert_eq!(std::fs::metadata(&ovf_path).expect("meta").len(), 0);
}

#[test]
fn interleaved_appends_from_multiple_handles_preserve_valid_chain() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("multi.jsonl");
    let log_a = AuditLog::open(&path).expect("open a");
    let log_b = AuditLog::open(&path).expect("open b");

    let r1 = log_a.append_at(10, sample_event("a1", "first")).expect("a1");
    let r2 = log_b.append_at(11, sample_event("b1", "second")).expect("b1");
    let r3 = log_a.append_at(12, sample_event("a2", "third")).expect("a2");
    let r4 = log_b.append_at(13, sample_event("b2", "fourth")).expect("b2");

    assert_eq!((r1.seq, r2.seq, r3.seq, r4.seq), (1, 2, 3, 4));
    assert_eq!(r2.prev_hash, r1.hash);
    assert_eq!(r3.prev_hash, r2.hash);
    assert_eq!(r4.prev_hash, r3.hash);

    let report = verify_chain(&path).expect("verify");
    assert!(report.valid, "{report:?}");
    assert_eq!(report.records, 4);
    assert_eq!(report.head_hash, r4.hash);

    #[cfg(unix)]
    {
        let target = dir.path().join("target.jsonl");
        std::fs::write(&target, "").expect("create target");
        let link = dir.path().join("link.jsonl");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        assert!(AuditLog::open(&link).is_err(), "symlink audit log must be rejected");
    }
}
