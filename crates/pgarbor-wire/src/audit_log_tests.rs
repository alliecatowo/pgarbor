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
        assert!(verify_chain(&link).is_err(), "verify_chain must reject symlink via O_NOFOLLOW");
        assert!(verify_chain(dir.path()).is_err(), "verify_chain must reject directory");
    }
}

#[test]
fn append_detects_rotation_truncation_and_same_length_overwrites() {
    use std::io::Write;
    let dir = tempfile::tempdir().expect("tempdir");

    // 1. Rotation / inode swap.
    let rot_path = dir.path().join("rot.jsonl");
    let rot = AuditLog::open(&rot_path).expect("open rot");
    rot.append_at(1, sample_event("e1", "alpha")).expect("append 1");
    let rotated = dir.path().join("rot.jsonl.1");
    std::fs::rename(&rot_path, &rotated).expect("rename");
    std::fs::write(&rot_path, "").expect("replace with fresh file");
    let err = rot.append_at(2, sample_event("e2", "beta")).expect_err("rotation must fail");
    assert_eq!(err.sqlstate.code(), "58030");

    // 2. Unlink.
    let unl_path = dir.path().join("unl.jsonl");
    let unl = AuditLog::open(&unl_path).expect("open unl");
    unl.append_at(1, sample_event("e1", "alpha")).expect("append 1");
    std::fs::remove_file(&unl_path).expect("unlink");
    assert!(unl.append_at(2, sample_event("e2", "beta")).is_err());

    // 3. Truncation.
    let trunc_path = dir.path().join("trunc.jsonl");
    let trunc = AuditLog::open(&trunc_path).expect("open trunc");
    trunc.append_at(1, sample_event("e1", "alpha")).expect("append 1");
    std::fs::write(&trunc_path, "").expect("truncate");
    let err = trunc.append_at(2, sample_event("e2", "beta")).expect_err("truncation must fail");
    assert_eq!(err.sqlstate.code(), "XX001");

    // 4. Same-length overwrite in middle record (detected on next append).
    let ow_path = dir.path().join("ow.jsonl");
    let ow = AuditLog::open(&ow_path).expect("open ow");
    ow.append_at(1, sample_event("e1", "aaaa")).expect("r1");
    ow.append_at(2, sample_event("e2", "bbbb")).expect("r2");
    ow.append_at(3, sample_event("e3", "cccc")).expect("r3");
    let mut data = std::fs::read(&ow_path).expect("read");
    let pos = data.windows(4).position(|w| w == b"bbbb").expect("find bbbb");
    data[pos] = b'X';
    std::fs::write(&ow_path, &data).expect("overwrite middle same length");
    let err = ow.append_at(4, sample_event("e4", "dddd")).expect_err("same-len overwrite must fail");
    assert_eq!(err.sqlstate.code(), "XX001");

    // 5. Tail overwrite followed by external append (detected before O(delta) verify).
    let tail_path = dir.path().join("tail.jsonl");
    let tail = AuditLog::open(&tail_path).expect("open tail");
    tail.append_at(1, sample_event("e1", "aaaa")).expect("r1");
    let mut data = std::fs::read(&tail_path).expect("read");
    let pos = data.windows(4).position(|w| w == b"aaaa").expect("find aaaa");
    data[pos] = b'Z';
    let mut f = std::fs::OpenOptions::new().write(true).open(&tail_path).expect("open raw");
    f.write_all(&data).expect("write tampered tail");
    f.write_all(b"{}\n").expect("append extra bytes");
    f.sync_data().expect("sync");
    drop(f);
    let err = tail.append_at(2, sample_event("e2", "bbbb")).expect_err("tail overwrite+append must fail");
    assert_eq!(err.sqlstate.code(), "XX001");

    // 6. Same-length forged valid chain rewrite must fail even if rewritten records verify standalone.
    let forge_path = dir.path().join("forge.jsonl");
    let forge = AuditLog::open(&forge_path).expect("open forge");
    let r1 = forge.append_at(100, sample_event("e1", "aaaa")).expect("r1");
    let r2 = forge.append_at(200, sample_event("e2", "bbbb")).expect("r2");
    let forged_e1 = sample_event("e1", "xxxx");
    let forged_wo1 = canonical_without_hash(1, 100, &forged_e1, GENESIS_PREV_HASH);
    let forged_h1 = compute_hash(GENESIS_PREV_HASH, &forged_wo1);
    let forged_e2 = sample_event("e2", "yyyy");
    let forged_wo2 = canonical_without_hash(2, 200, &forged_e2, &forged_h1);
    let forged_h2 = compute_hash(&forged_h1, &forged_wo2);
    let mut forged_buf = format!(
        "{},\"hash\":\"{forged_h1}\"}}\n{},\"hash\":\"{forged_h2}\"}}\n",
        &forged_wo1[..forged_wo1.len() - 1],
        &forged_wo2[..forged_wo2.len() - 1],
    );
    assert_eq!(forged_buf.len(), std::fs::metadata(&forge_path).expect("meta").len() as usize);
    assert_ne!(forged_h2, r2.hash);
    let _ = r1;
    // Wait briefly so mtime/ctime changes on filesystems with coarse timestamps.
    std::thread::sleep(std::time::Duration::from_millis(10));
    std::fs::write(&forge_path, forged_buf.as_bytes()).expect("write forged chain");
    assert!(verify_chain(&forge_path).expect("standalone forged chain").valid);
    let err = forge.append_at(300, sample_event("e3", "cccc")).expect_err("forged rewrite must fail");
    assert_eq!(err.sqlstate.code(), "XX001");
    forged_buf.clear();

    // 7. Oversized append record is rejected before writing.
    let big_path = dir.path().join("big_append.jsonl");
    let big = AuditLog::open(&big_path).expect("open big");
    let err = big.append_at(1, sample_event("e", &"z".repeat(MAX_LINE_BYTES))).expect_err("oversized append");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(std::fs::metadata(&big_path).expect("meta").len(), 0);
}

#[cfg(unix)]
#[test]
fn verify_chain_and_open_reject_fifo_without_blocking() {
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::Duration;

    let dir = tempfile::tempdir().expect("tempdir");
    let fifo = dir.path().join("audit.fifo");
    let status = Command::new("mkfifo").arg(&fifo).status().expect("spawn mkfifo");
    assert!(status.success(), "mkfifo failed: {status}");

    let (tx, rx) = mpsc::channel();
    let fifo_verify = fifo.clone();
    std::thread::spawn(move || {
        let _ = tx.send(verify_chain(&fifo_verify).map(|_| ()));
    });
    let res = rx.recv_timeout(Duration::from_secs(2)).expect("verify_chain must not hang on FIFO");
    assert!(res.is_err(), "verify_chain must reject FIFO");
    let err = res.expect_err("err");
    assert_eq!(err.sqlstate.code(), "58030");

    let (tx2, rx2) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx2.send(AuditLog::open(&fifo).map(|_| ()));
    });
    let res2 = rx2.recv_timeout(Duration::from_secs(2)).expect("AuditLog::open must not hang on FIFO");
    assert!(res2.is_err(), "AuditLog::open must reject FIFO");
}

#[cfg(unix)]
#[test]
fn open_regular_file_create_append_rejects_fifo_without_blocking() {
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::Duration;

    let dir = tempfile::tempdir().expect("tempdir");
    let fifo = dir.path().join("append.fifo");
    let status = Command::new("mkfifo").arg(&fifo).status().expect("spawn mkfifo");
    assert!(status.success(), "mkfifo failed: {status}");

    let (tx, rx) = mpsc::channel();
    let fifo_open = fifo.clone();
    std::thread::spawn(move || {
        let _ = tx.send(open_regular_file(&fifo_open, true).map(|_| ()));
    });
    let res = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("open_regular_file(create_append=true) must not block on FIFO");
    let err = res.expect_err("open_regular_file(create_append=true) must reject FIFO");
    assert_eq!(err.sqlstate.code(), "58030");
}
