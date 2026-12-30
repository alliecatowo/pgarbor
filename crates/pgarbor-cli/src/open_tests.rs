use super::*;

#[test]
fn missing_file_has_init_hint() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("missing.pga");
    let err = require_exists(&path).expect_err("missing path must fail");
    assert_eq!(err.exit, crate::exit::Exit::NOT_FOUND);
    assert_eq!(err.message, format!("database file \"{}\" does not exist", path.display()));
    assert!(err.hint.as_deref().unwrap_or_default().starts_with("create it with: pgarbor init "));
}

#[test]
fn nearby_database_is_the_closest_pga_file_of_the_directory() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("mydb.pga"), b"").expect("write");
    std::fs::write(dir.path().join("mydbb.txt"), b"").expect("write");
    assert_eq!(nearby_database(&dir.path().join("mydv.pga")), Some(dir.path().join("mydb.pga")));
    assert_eq!(nearby_database(&dir.path().join("mydb")), Some(dir.path().join("mydb.pga")));
    assert_eq!(nearby_database(&dir.path().join("elsewhere.pga")), None);
}

#[test]
fn require_exists_accepts_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("present.pga");
    std::fs::write(&path, b"").expect("write test file");
    assert!(require_exists(&path).is_ok());
}

#[test]
fn garbage_file_is_reported_as_corrupt() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("garbage.pga");
    std::fs::write(&path, b"not a database").expect("write test file");
    let err = open_container_readonly(&path, VerifyLevel::Roots).expect_err("garbage must fail");
    assert_eq!(err.exit, crate::exit::Exit::CORRUPT);
    assert!(err.message.contains("not a PGArbor database") || err.message.contains("corrupt"));
}

#[derive(Clone, Default)]
struct TestBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl TestBuf {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("lock")).into_owned()
    }
}

impl std::io::Write for TestBuf {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("lock").extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn run_cli(args: &[&str]) -> (crate::exit::Exit, String, String) {
    let out = TestBuf::default();
    let err = TestBuf::default();
    let out_c = out.clone();
    let err_c = err.clone();
    let exit = crate::run_with(args.iter().copied(), |cli| {
        crate::ctx::Ctx::with_sinks(cli.json, Box::new(out_c), Box::new(err_c))
    });
    (exit, out.text(), err.text())
}

fn write_secret_file(path: &Path, contents: impl AsRef<[u8]>) {
    std::fs::write(path, contents).expect("write key file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).expect("chmod 600");
    }
}

#[test]
fn key_loading_rejects_both_flags_and_parses_formats() {
    let dir = tempfile::tempdir().expect("tempdir");
    let raw_path = dir.path().join("raw.key");
    let hex_path = dir.path().join("hex.key");
    let pp_path = dir.path().join("pp.key");
    let pp32_path = dir.path().join("pp32.key");
    write_secret_file(&raw_path, [0x42u8; 32]);
    write_secret_file(&hex_path, format!("hex:{}\n", "42".repeat(32)));
    write_secret_file(&pp_path, "passphrase:correct horse battery staple\n");
    let pp32_text = "passphrase:twentyonecharsecret!!";
    assert_eq!(pp32_text.len(), ENCRYPTION_KEY_LEN);
    write_secret_file(&pp32_path, pp32_text);

    let k_raw = load_encryption_key(None, Some(&raw_path)).expect("load raw").expect("some");
    let k_hex = load_encryption_key(None, Some(&hex_path)).expect("load hex").expect("some");
    assert_eq!(k_raw.as_bytes(), k_hex.as_bytes());

    let k_pp = load_encryption_key(None, Some(&pp_path)).expect("load pp").expect("some");
    assert_ne!(k_pp.as_bytes(), k_raw.as_bytes());

    let k_pp32 = load_encryption_key(None, Some(&pp32_path)).expect("load pp32").expect("some");
    assert_ne!(k_pp32.as_bytes(), pp32_text.as_bytes(), "32-byte passphrase must run KDF, not raw bytes");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let open_path = dir.path().join("open.key");
        std::fs::write(&open_path, [0x42u8; 32]).expect("write open key");
        std::fs::set_permissions(&open_path, std::fs::Permissions::from_mode(0o644)).expect("chmod 644");
        let err = load_encryption_key(None, Some(&open_path)).expect_err("world-readable key must fail");
        assert_eq!(err.exit, crate::exit::Exit::USAGE);
    }

    let err = load_encryption_key(Some("IGNORED_VAR"), Some(&raw_path)).expect_err("both flags");
    assert_eq!(err.exit, crate::exit::Exit::USAGE);
}

#[test]
fn cli_encrypt_exec_compact_doctor_and_fail_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("secret.pga");
    let key_file = dir.path().join("master.key");
    let wrong_key_file = dir.path().join("wrong.key");
    write_secret_file(&key_file, format!("{}\n", "ab".repeat(32)));
    write_secret_file(&wrong_key_file, format!("{}\n", "cd".repeat(32)));

    let db_s = db.to_str().expect("utf8");
    let key_s = key_file.to_str().expect("utf8");
    let wrong_s = wrong_key_file.to_str().expect("utf8");
    let secret = "PGARBOR_CLI_SECRET_MARKER_XYZ123";

    // init --encrypt without key fails with usage exit code 64.
    let (e, _, err) = run_cli(&["pgarbor", "init", "--encrypt", db_s]);
    assert_eq!(e, crate::exit::Exit::USAGE, "{err}");

    // init --encrypt with --key-file succeeds.
    let (e, _, err) = run_cli(&["pgarbor", "init", "--encrypt", "--key-file", key_s, db_s]);
    assert_eq!(e, crate::exit::Exit::OK, "{err}");

    // exec insert & select.
    let sql = format!("CREATE TABLE notes(id int primary key, body text); INSERT INTO notes VALUES (1, '{secret}');");
    let (e, _, err) = run_cli(&["pgarbor", "exec", "--key-file", key_s, db_s, "-c", &sql]);
    assert_eq!(e, crate::exit::Exit::OK, "{err}");

    let (e, out, err) = run_cli(&["pgarbor", "exec", "--key-file", key_s, db_s, "-c", "SELECT body FROM notes"]);
    assert_eq!(e, crate::exit::Exit::OK, "{err}");
    assert!(out.contains(secret), "{out}");

    // Raw file leaks zero plaintext.
    let raw = std::fs::read(&db).expect("read raw");
    assert!(
        !raw.windows(secret.len()).any(|w| w == secret.as_bytes()),
        "raw encrypted .pga leaked plaintext"
    );

    // exec without key fails closed and leaves bytes untouched.
    let (e, _, err) = run_cli(&["pgarbor", "exec", db_s, "-c", "SELECT 1"]);
    assert_eq!(e, crate::exit::Exit::CORRUPT, "{err}");
    assert!(err.contains("encrypted"), "{err}");
    assert_eq!(std::fs::read(&db).expect("raw after no-key"), raw);

    // exec with wrong key fails closed.
    let (e, _, err) = run_cli(&["pgarbor", "exec", "--key-file", wrong_s, db_s, "-c", "SELECT body FROM notes"]);
    assert_ne!(e, crate::exit::Exit::OK, "wrong key must fail: {err}");

    // compact --key-file succeeds and preserves encryption.
    let (e, _, err) = run_cli(&["pgarbor", "compact", "--key-file", key_s, db_s]);
    assert_eq!(e, crate::exit::Exit::OK, "{err}");
    let compacted = std::fs::read(&db).expect("read compacted");
    assert!(
        !compacted.windows(secret.len()).any(|w| w == secret.as_bytes()),
        "compacted .pga leaked plaintext"
    );

    // doctor --key-file succeeds.
    let (e, out, err) = run_cli(&["pgarbor", "doctor", "--key-file", key_s, db_s]);
    assert_eq!(e, crate::exit::Exit::OK, "stdout={out} stderr={err}");

    // Verify data still readable after compact.
    let (e, out, err) = run_cli(&["pgarbor", "exec", "--key-file", key_s, db_s, "-c", "SELECT body FROM notes"]);
    assert_eq!(e, crate::exit::Exit::OK, "{err}");
    assert!(out.contains(secret), "{out}");
}

#[cfg(unix)]
#[test]
fn inspect_wal_sidecar_rejects_symlink_and_non_regular_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("wal_check.pga");
    let db_s = db.to_str().expect("utf8");
    let (e, _, err) = run_cli(&["pgarbor", "init", db_s]);
    assert_eq!(e, crate::exit::Exit::OK, "{err}");

    let container = open_container_readonly(&db, VerifyLevel::Roots).expect("open container");
    assert!(matches!(inspect_wal_sidecar(&db, &container), WalSidecarStatus::Absent));

    let wal_path = pgarbor_storage::wal::wal_path_for(&db);
    let target = dir.path().join("real.wal");
    std::fs::write(&target, b"").expect("write target");
    std::os::unix::fs::symlink(&target, &wal_path).expect("symlink");
    match inspect_wal_sidecar(&db, &container) {
        WalSidecarStatus::Error { message, .. } => {
            assert_eq!(message, "micro-WAL path is not a regular file");
        }
        _ => panic!("expected symlink rejection error"),
    }

    std::fs::remove_file(&wal_path).expect("remove symlink");
    std::fs::create_dir(&wal_path).expect("mkdir wal");
    match inspect_wal_sidecar(&db, &container) {
        WalSidecarStatus::Error { message, .. } => {
            assert_eq!(message, "micro-WAL path is not a regular file");
        }
        _ => panic!("expected directory rejection error"),
    }
}
