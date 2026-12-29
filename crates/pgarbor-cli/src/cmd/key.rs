//! `pgarbor key rotate` and `pgarbor key status`: online encryption key rotation and status.
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use pgarbor_storage::EncryptionKey;

use crate::cli::DbFlag;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::open::{active_encryption_key, load_encryption_key, require_exists};
use crate::paths::resolve_db;

/// Subcommands for `pgarbor key`.
#[derive(Subcommand, Debug)]
pub enum KeyCommand {
    /// Rotate the master encryption key of an encrypted database file.
    #[command(after_help = "Examples:\n  pgarbor key rotate app.pga --key-file old.key --new-key-file new.key\n  pgarbor key rotate --db app.pga --key-env OLD_KEY --new-key-env NEW_KEY")]
    Rotate(KeyRotateArgs),
    /// Inspect encryption status and optionally verify the active key on a database file.
    #[command(after_help = "Examples:\n  pgarbor key status app.pga\n  pgarbor --json key status app.pga --key-file master.key")]
    Status(KeyStatusArgs),
}

/// Arguments for `pgarbor key rotate`.
#[derive(Args, Debug)]
pub struct KeyRotateArgs {
    /// Database file (may be given with --db instead).
    #[arg(value_name = "FILE")]
    pub file: Option<PathBuf>,
    #[command(flatten)]
    pub db: DbFlag,
    /// File holding the new 256-bit encryption key (mode 0600 on Unix).
    #[arg(long = "new-key-file", value_name = "PATH", conflicts_with = "new_key_env")]
    pub new_key_file: Option<PathBuf>,
    /// Environment variable holding the new 256-bit encryption key.
    #[arg(long = "new-key-env", value_name = "VAR")]
    pub new_key_env: Option<String>,
}

/// Arguments for `pgarbor key status`.
#[derive(Args, Debug)]
pub struct KeyStatusArgs {
    /// Database file (may be given with --db instead).
    #[arg(value_name = "FILE")]
    pub file: Option<PathBuf>,
    #[command(flatten)]
    pub db: DbFlag,
}

/// Dispatch `pgarbor key ...`.
pub fn run(ctx: &mut Ctx, cmd: &KeyCommand) -> CliResult<Exit> {
    match cmd {
        KeyCommand::Rotate(args) => run_rotate(ctx, args),
        KeyCommand::Status(args) => run_status(ctx, args),
    }
}

fn load_new_key(key_env: Option<&str>, key_file: Option<&Path>) -> CliResult<EncryptionKey> {
    match (key_env, key_file) {
        (None, None) => Err(CliError::usage(
            "new encryption key required; pass --new-key-file or --new-key-env",
        )),
        (Some(_), Some(_)) => Err(CliError::usage(
            "cannot specify both --new-key-env and --new-key-file",
        )),
        _ => load_encryption_key(key_env, key_file)?
            .ok_or_else(|| CliError::usage("new encryption key is missing")),
    }
}

fn map_lock_hint(mut err: CliError, action: &str) -> CliError {
    if err.exit == Exit::LOCKED {
        err.hint = Some(format!("stop the server ({action} needs exclusive access)"));
    }
    err
}

fn run_rotate(ctx: &mut Ctx, args: &KeyRotateArgs) -> CliResult<Exit> {
    let path = resolve_db(args.file.as_deref(), args.db.db.as_deref())?;
    let new_key = load_new_key(args.new_key_env.as_deref(), args.new_key_file.as_deref())?;

    #[cfg(not(target_arch = "wasm32"))]
    {
        let old_key = match active_encryption_key() {
            Some(key) => key,
            None => {
                require_exists(&path)?;
                let status = pgarbor_storage::gc::rekey::key_status(&path).map_err(CliError::from)?;
                if !status.encrypted {
                    return Err(CliError::usage(format!(
                        "database file \"{}\" is not encrypted",
                        path.display()
                    ))
                    .with_hint("Key rotation applies only to containers created with encryption at rest."));
                }
                return Err(CliError::usage(
                    "old encryption key required; pass global --key-file or --key-env",
                ));
            }
        };

        let report = pgarbor_storage::gc::rekey::rekey_container(&path, &old_key, &new_key)
            .map_err(|e| map_lock_hint(CliError::from(e), "key rotation"))?;

        if ctx.json {
            ctx.emit_json(&report)?;
        } else {
            ctx.out_line(&format!(
                "rotated encryption key for {}: {} pages re-encrypted ({} bytes, tag {}, commit {})",
                report.path,
                report.pages_rekeyed,
                report.file_bytes,
                report.cipher_tag_version,
                report.commit_seq
            ));
        }
        Ok(Exit::OK)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (ctx, path, new_key);
        Err(CliError::usage("key rotation is unavailable on wasm32 targets"))
    }
}

fn run_status(ctx: &mut Ctx, args: &KeyStatusArgs) -> CliResult<Exit> {
    let path = resolve_db(args.file.as_deref(), args.db.db.as_deref())?;
    require_exists(&path)?;
    let probe_key = active_encryption_key();

    #[cfg(not(target_arch = "wasm32"))]
    {
        let report = pgarbor_storage::gc::rekey::key_status_with_key(&path, probe_key.as_ref())
            .map_err(CliError::from)?;
        if ctx.json {
            ctx.emit_json(&report)?;
        } else {
            ctx.out_line(&format_key_status(&report));
        }
        Ok(Exit::OK)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (ctx, path, probe_key);
        Err(CliError::usage("key status is unavailable on wasm32 targets"))
    }
}

/// Render a human-readable summary of [`pgarbor_storage::gc::rekey::KeyStatusReport`].
pub fn format_key_status(report: &pgarbor_storage::gc::rekey::KeyStatusReport) -> String {
    let mut lines: Vec<(&str, String)> = vec![
        ("file", report.path.clone()),
        ("encrypted", report.encrypted.to_string()),
        ("page_size", report.page_size.to_string()),
        ("page_count", report.page_count.to_string()),
        (
            "cipher_tag_version",
            report.cipher_tag_version.unwrap_or("none").to_string(),
        ),
        ("file_bytes", report.file_bytes.to_string()),
    ];
    if report.encrypted {
        let valid = match report.key_valid {
            Some(true) => "true",
            Some(false) => "false",
            None => "not checked",
        };
        lines.push(("key_valid", valid.to_string()));
    }
    let width = lines.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    lines
        .into_iter()
        .map(|(k, v)| {
            let label = format!("{k}:");
            let pad = " ".repeat((width + 2).saturating_sub(label.len()));
            format!("{label}{pad}{v}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn run_cli(args: &[&str]) -> (Exit, String, String) {
        let out = TestBuf::default();
        let err = TestBuf::default();
        let out_c = out.clone();
        let err_c = err.clone();
        let exit = crate::run_with(args.iter().copied(), |cli| {
            Ctx::with_sinks(cli.json, Box::new(out_c), Box::new(err_c))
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
    fn cli_key_rotate_and_status_roundtrip_and_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("rot.pga");
        let old_key = dir.path().join("old.key");
        let new_key = dir.path().join("new.key");
        write_secret_file(&old_key, format!("{}\n", "11".repeat(32)));
        write_secret_file(&new_key, format!("{}\n", "22".repeat(32)));

        let db_s = db.to_str().expect("utf8");
        let old_s = old_key.to_str().expect("utf8");
        let new_s = new_key.to_str().expect("utf8");
        let secret = "PGARBOR_KEY_ROTATE_SECRET_777";

        let (e, _, err) = run_cli(&["pgarbor", "init", "--encrypt", "--key-file", old_s, db_s]);
        assert_eq!(e, Exit::OK, "{err}");

        let sql = format!("CREATE TABLE s(id int primary key, v text); INSERT INTO s VALUES (1, '{secret}');");
        let (e, _, err) = run_cli(&["pgarbor", "exec", "--key-file", old_s, db_s, "-c", &sql]);
        assert_eq!(e, Exit::OK, "{err}");

        // Status JSON without key.
        let (e, out, err) = run_cli(&["pgarbor", "--json", "key", "status", db_s]);
        assert_eq!(e, Exit::OK, "{err}");
        let v: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(v["encrypted"], true);
        assert_eq!(v["cipher_tag_version"], "PGARBOR-TAG-V2");
        assert!(v["key_valid"].is_null());
        assert!(v["page_count"].as_u64().unwrap_or(0) >= 1);
        assert!(v["file_bytes"].as_u64().unwrap_or(0) > 8192);

        // Status human with valid old key.
        let (e, out, err) = run_cli(&["pgarbor", "key", "status", "--key-file", old_s, db_s]);
        assert_eq!(e, Exit::OK, "{err}");
        assert!(out.contains("encrypted:          true"), "{out}");
        assert!(out.contains("cipher_tag_version: PGARBOR-TAG-V2"), "{out}");
        assert!(out.contains("key_valid:          true"), "{out}");

        // Rotate using old key -> new key (--json).
        let (e, out, err) = run_cli(&[
            "pgarbor", "--json", "key", "rotate", db_s, "--key-file", old_s, "--new-key-file", new_s,
        ]);
        assert_eq!(e, Exit::OK, "{err}");
        let rot: serde_json::Value = serde_json::from_str(&out).expect("rotate json");
        assert_eq!(rot["cipher_tag_version"], "PGARBOR-TAG-V2");
        assert_eq!(rot["pages_rekeyed"], rot["page_count"]);

        // Reopen with new key reads the secret row.
        let (e, out, err) = run_cli(&["pgarbor", "exec", "--key-file", new_s, db_s, "-c", "SELECT v FROM s"]);
        assert_eq!(e, Exit::OK, "{err}");
        assert!(out.contains(secret), "{out}");

        // Old key now fails status check and exec.
        let (e, out, err) = run_cli(&["pgarbor", "--json", "key", "status", "--key-file", old_s, db_s]);
        assert_eq!(e, Exit::OK, "{err}");
        let v_old: serde_json::Value = serde_json::from_str(&out).expect("status old json");
        assert_eq!(v_old["key_valid"], false);

        let (e, _, _err) = run_cli(&["pgarbor", "exec", "--key-file", old_s, db_s, "-c", "SELECT v FROM s"]);
        assert_ne!(e, Exit::OK);
    }

    #[test]
    fn cli_key_rotate_rejects_bad_keys_and_unencrypted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let plain = dir.path().join("plain.pga");
        let enc = dir.path().join("enc.pga");
        let old_key = dir.path().join("old.key");
        let new_key = dir.path().join("new.key");
        let empty_key = dir.path().join("empty.key");
        let wrong_key = dir.path().join("wrong.key");
        write_secret_file(&old_key, format!("{}\n", "aa".repeat(32)));
        write_secret_file(&new_key, format!("{}\n", "bb".repeat(32)));
        write_secret_file(&empty_key, "");
        write_secret_file(&wrong_key, format!("{}\n", "cc".repeat(32)));

        let plain_s = plain.to_str().expect("utf8");
        let enc_s = enc.to_str().expect("utf8");
        let old_s = old_key.to_str().expect("utf8");
        let new_s = new_key.to_str().expect("utf8");
        let empty_s = empty_key.to_str().expect("utf8");
        let wrong_s = wrong_key.to_str().expect("utf8");

        let (e, _, err) = run_cli(&["pgarbor", "init", plain_s]);
        assert_eq!(e, Exit::OK, "{err}");
        let (e, _, err) = run_cli(&["pgarbor", "init", "--encrypt", "--key-file", old_s, enc_s]);
        assert_eq!(e, Exit::OK, "{err}");

        // Status on unencrypted DB reports encrypted: false.
        let (e, out, err) = run_cli(&["pgarbor", "--json", "key", "status", plain_s]);
        assert_eq!(e, Exit::OK, "{err}");
        let st: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(st["encrypted"], false);
        assert!(st["cipher_tag_version"].is_null());
        assert!(st["key_valid"].is_null());

        // Rotate refuses unencrypted DB.
        let (e, _, err) = run_cli(&["pgarbor", "key", "rotate", plain_s, "--new-key-file", new_s]);
        assert_eq!(e, Exit::USAGE, "{err}");
        assert!(err.contains("not encrypted"), "{err}");

        // Missing new key flag fails with USAGE.
        let (e, _, err) = run_cli(&["pgarbor", "key", "rotate", enc_s, "--key-file", old_s]);
        assert_eq!(e, Exit::USAGE, "{err}");

        // Empty new key file fails with USAGE.
        let (e, _, err) = run_cli(&[
            "pgarbor", "key", "rotate", enc_s, "--key-file", old_s, "--new-key-file", empty_s,
        ]);
        assert_eq!(e, Exit::USAGE, "{err}");

        // World-readable new key file rejected on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let open_key = dir.path().join("open.key");
            std::fs::write(&open_key, format!("{}\n", "dd".repeat(32))).expect("write");
            std::fs::set_permissions(&open_key, std::fs::Permissions::from_mode(0o644)).expect("chmod");
            let (e, _, err) = run_cli(&[
                "pgarbor", "key", "rotate", enc_s, "--key-file", old_s,
                "--new-key-file", open_key.to_str().expect("utf8"),
            ]);
            assert_eq!(e, Exit::USAGE, "{err}");
            assert!(err.contains("chmod 600"), "{err}");
        }

        // Wrong old key fails and leaves original encrypted DB intact.
        let before = std::fs::read(&enc).expect("before");
        let (e, _, err) = run_cli(&[
            "pgarbor", "key", "rotate", enc_s, "--key-file", wrong_s, "--new-key-file", new_s,
        ]);
        assert_eq!(e, Exit::CORRUPT, "{err}");
        assert_eq!(std::fs::read(&enc).expect("after"), before);
    }
}
